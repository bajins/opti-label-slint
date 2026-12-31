//! OCR 引擎抽象与生效引擎选择。
//!
//! 核心逻辑：以 trait 隔离「文本识别」与「条码扫描」两类后端；生效引擎按配置的引擎类型、
//! 模型档位与 OneOCR 原生组件可用性裁决——档位与引擎支持集不匹配时收敛到该引擎的默认
//! 档位；配置 OneOCR 但原生组件不可用时返回错误阻断识别（与源 `effectiveEngine` 一致，
//! 不回退 PaddleOCR）。
//! 设计意图：选择逻辑保持纯函数，便于单测覆盖全部组合；具体后端实现（Paddle 引擎池、
//! rxing 扫描器）只依赖 trait，后续 OneOCR 适配无需改动调用方。

use std::path::Path;

use image::DynamicImage;
use ol_core::error::AppError;
use ol_core::model::ocr::Barcode;
use ol_core::model::{ModelTier, OcrEngineType};

pub mod oneocr;
pub mod paddle;

pub use ol_core::rule::block::OcrTextBlock;
pub use oneocr::{OneOcrPool, find_native_dir, is_available};
pub use paddle::{ModelPaths, PaddlePool, model_paths};

/// 文本识别后端：文件入口与内存图像入口，二者结果语义一致。
pub trait OcrEngineBackend: Send + Sync {
    /// 识别图片文件中的文本行。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `tier`：模型档位。
    fn recognize_file(&self, path: &Path, tier: ModelTier) -> Result<Vec<OcrTextBlock>, AppError>;

    /// 识别已解码图像中的文本行。
    ///
    /// 形参 `image`：已解码图像；
    /// 形参 `tier`：模型档位。
    fn recognize_image(
        &self,
        image: &DynamicImage,
        tier: ModelTier,
    ) -> Result<Vec<OcrTextBlock>, AppError>;

    /// 判断引擎是否支持指定档位（不含模型文件存在性检查）。
    ///
    /// 形参 `tier`：模型档位。
    fn is_available(&self, tier: ModelTier) -> bool;

    /// 销毁当前缓存的引擎资源，下次识别按需重建。
    fn invalidate(&self);
}

/// 条码扫描后端。
pub trait BarcodeScannerBackend: Send + Sync {
    /// 只扫描二维矩阵码（QR/DataMatrix/PDF417/Aztec/MaxiCode）。
    ///
    /// 形参 `path`：待扫描图片路径。
    fn scan_matrix(&self, path: &Path) -> Result<Vec<Barcode>, AppError>;

    /// 只扫描已解码图像中的二维矩阵码。
    ///
    /// 形参 `image`：已解码图像；
    /// 形参 `path`：图片路径，仅用于日志与诊断，可为 `None`。
    fn scan_matrix_image(
        &self,
        image: &DynamicImage,
        path: Option<&Path>,
    ) -> Result<Vec<Barcode>, AppError>;

    /// 扫描常用一维码与二维码。
    ///
    /// 形参 `path`：待扫描图片路径。
    fn scan_all(&self, path: &Path) -> Result<Vec<Barcode>, AppError>;
}

/// 生效引擎与档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineSelection {
    /// 实际使用的引擎类型。
    pub engine: OcrEngineType,
    /// 实际使用的模型档位。
    pub tier: ModelTier,
}

/// 裁决本次识别实际使用的引擎与档位。
///
/// 配置 PaddleOCR 时保留其受支持档位（OneOCR 档位收敛为 `V6Small`）；
/// 配置 OneOCR 且原生组件可用时使用 OneOCR（Paddle 档位收敛为 `SnippingTool`）；
/// 配置 OneOCR 但原生组件不可用时返回错误阻断识别，不回退 PaddleOCR。
///
/// 形参 `configured`：配置的引擎类型；
/// 形参 `configured_tier`：配置的模型档位；
/// 形参 `one_ocr_available`：OneOCR 原生组件是否可用。
///
/// 返回 `Err` 表示配置的 OCR 引擎在本机不可用，错误文案与源实现一致。
pub fn effective_engine(
    configured: OcrEngineType,
    configured_tier: ModelTier,
    one_ocr_available: bool,
) -> Result<EngineSelection, AppError> {
    let tier = supported_tier(configured, configured_tier);
    match configured {
        OcrEngineType::RustPaddleOcr => Ok(EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier,
        }),
        OcrEngineType::OneOcr if one_ocr_available => Ok(EngineSelection {
            engine: OcrEngineType::OneOcr,
            tier,
        }),
        OcrEngineType::OneOcr => Err(AppError::internal(format!(
            "OCR 引擎 {}（{}）不可用，请在系统配置中切换引擎",
            configured.display_name(),
            tier.display_name()
        ))),
    }
}

/// 返回档位在该引擎支持集内时的原值，否则回退该引擎的默认档位。
///
/// 形参 `engine`：目标引擎；
/// 形参 `tier`：候选档位。
fn supported_tier(engine: OcrEngineType, tier: ModelTier) -> ModelTier {
    if engine.supported_tiers().contains(&tier) {
        tier
    } else {
        engine.default_tier()
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineSelection, effective_engine};
    use ol_core::model::{ModelTier, OcrEngineType};

    #[test]
    fn should_resolve_effective_engine_and_reject_unavailable_one_ocr() {
        let paddle = |tier| EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier,
        };
        let one_ocr = |tier| EngineSelection {
            engine: OcrEngineType::OneOcr,
            tier,
        };

        // Paddle 配置保留自身档位，与 OneOCR 可用性无关。
        for tier in [ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium] {
            assert_eq!(
                effective_engine(OcrEngineType::RustPaddleOcr, tier, false).unwrap(),
                paddle(tier)
            );
            assert_eq!(
                effective_engine(OcrEngineType::RustPaddleOcr, tier, true).unwrap(),
                paddle(tier)
            );
        }

        // OneOCR 可用时使用 OneOCR 自身档位。
        for tier in [ModelTier::SnippingTool, ModelTier::Photos] {
            assert_eq!(
                effective_engine(OcrEngineType::OneOcr, tier, true).unwrap(),
                one_ocr(tier)
            );
        }

        // OneOCR 不可用时阻断识别并返回源一致错误文案，不回退 PaddleOCR。
        let error = effective_engine(OcrEngineType::OneOcr, ModelTier::Photos, false)
            .expect_err("OneOCR 不可用应阻断");
        assert_eq!(
            error.to_string(),
            "OCR 引擎 OneOCR（Photos）不可用，请在系统配置中切换引擎"
        );
        let error = effective_engine(OcrEngineType::OneOcr, ModelTier::V6Medium, false)
            .expect_err("OneOCR 不可用应阻断");
        assert_eq!(
            error.to_string(),
            "OCR 引擎 OneOCR（SnippingTool）不可用，请在系统配置中切换引擎"
        );

        // 档位与引擎支持集不匹配时收敛到该引擎默认档位。
        assert_eq!(
            effective_engine(OcrEngineType::RustPaddleOcr, ModelTier::Photos, true).unwrap(),
            paddle(ModelTier::V6Small)
        );
        assert_eq!(
            effective_engine(OcrEngineType::RustPaddleOcr, ModelTier::SnippingTool, false).unwrap(),
            paddle(ModelTier::V6Small)
        );
        assert_eq!(
            effective_engine(OcrEngineType::OneOcr, ModelTier::V6Tiny, true).unwrap(),
            one_ocr(ModelTier::SnippingTool)
        );
    }
}
