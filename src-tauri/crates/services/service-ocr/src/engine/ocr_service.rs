use crate::core::errors::OCRError;
use crate::engine::ocr_engine::OcrEngine;
use crate::models::text_region::TextRegion;
use image::DynamicImage;
use shared_contracts::paths::resolve_models_base_dir;
use std::path::{Path, PathBuf};

pub struct OcrService;

impl OcrService {
    /// 默认模型寻址：统一从模型基准区拼子路径（含旧 tool-pdf-parse 布局兼容）。
    pub fn resolve_default_det_model_path() -> PathBuf {
        let base_dir = resolve_models_base_dir();
        let candidates = [
            base_dir
                .join("service-ocr")
                .join("PP-OCRv6_small")
                .join("pp-ocrv6_small_det.onnx"),
            base_dir
                .join("tool-pdf-parse")
                .join("PP-OCRv6_medium_det")
                .join("model.onnx"),
        ];
        let primary = candidates[0].clone();
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(primary)
    }

    pub fn resolve_default_rec_model_path() -> PathBuf {
        let base_dir = resolve_models_base_dir();
        let candidates = [
            base_dir
                .join("service-ocr")
                .join("PP-OCRv6_small")
                .join("pp-ocrv6_small_rec.onnx"),
            base_dir
                .join("tool-pdf-parse")
                .join("PP-OCRv6_medium_rec")
                .join("model.onnx"),
        ];
        let primary = candidates[0].clone();
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(primary)
    }

    pub fn resolve_default_dict_path() -> PathBuf {
        let base_dir = resolve_models_base_dir();
        let candidates = [
            base_dir
                .join("service-ocr")
                .join("PP-OCRv6_small")
                .join("ppocrv6_dict.txt"),
            base_dir
                .join("tool-pdf-parse")
                .join("PP-OCRv6_medium_rec")
                .join("ppocrv6_dict.txt"),
        ];
        let primary = candidates[0].clone();
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(primary)
    }

    pub fn default_engine() -> Result<OcrEngine, OCRError> {
        let det_path = Self::resolve_default_det_model_path();
        let rec_path = Self::resolve_default_rec_model_path();
        let dict_path = Self::resolve_default_dict_path();
        OcrEngine::new(&det_path, &rec_path, &dict_path)
    }

    pub fn run_ocr_default(img: DynamicImage) -> Result<Vec<TextRegion>, OCRError> {
        let mut engine = Self::default_engine()?;
        engine.process_image(img)
    }

    pub fn run_ocr(
        det_model_path: &Path,
        rec_model_path: &Path,
        dict_path: &Path,
        img: DynamicImage,
    ) -> Result<Vec<TextRegion>, OCRError> {
        let mut engine = OcrEngine::new(det_model_path, rec_model_path, dict_path)?;
        engine.process_image(img)
    }
}
