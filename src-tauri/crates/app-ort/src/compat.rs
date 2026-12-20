//! 下游兼容扩展：`ai-forge` 桌面服务依赖的数组口径推理方法。
//!
//! 迁自 `ai-forge` 仓内 `core-onnx-infer` 副本的桌面端新增部分（`vne-sdk` 零改动）。
//! 全部方法基于 `core-onnx-infer` 的公开零拷贝原语
//! （[`OrtInfer::infer_f32_view`] / [`OrtInfer::infer_multi_f32_view`]）实现，零裸
//! `.unwrap()`；输出类型或形状不符时显式返回错误，绝不静默兜底。

use std::borrow::Cow;

use core_onnx_infer::{OrtInfer, OrtInferError, OrtSessionConfig};
use ndarray::{Array2, Array3, Array4};

/// 控制流类模型（含 if/loop 子图）必须走 CPU 分区。
///
/// 语义等同于 `OrtSessionConfig::for_cpu()`；下游 `service-formula` 的既有入口。
pub fn for_control_flow_config() -> OrtSessionConfig {
    OrtSessionConfig::for_cpu()
}

/// 桌面服务兼容扩展。签名与升级前仓内副本保持一致。
pub trait OrtInferExt {
    /// `Array4` 输入 → `Array4` 输出（超分 / DB 检测口径）。
    fn infer_array4(&mut self, input: &Array4<f32>) -> Result<Array4<f32>, OrtInferError>;

    /// `Array4` 输入 → 拥有所有权的 3D 输出（CRNN 识别口径）。
    fn infer_array3(&mut self, input: &Array4<f32>) -> Result<Array3<f32>, OrtInferError>;

    /// PP-DocLayout 专有：`image` + 可选 `im_shape` / `scale_factor` 三输入 → 2D 输出。
    ///
    /// 输入名按「含 `image` / `im_shape` / `scale` 子串」在真实声明名里匹配；
    /// `image` 匹配不到就退回首输入，**不猜**张量顺序。
    fn infer_scale_aware_array2(
        &mut self,
        image_input: &Array4<f32>,
        orig_shape: (f32, f32),
    ) -> Result<Array2<f32>, OrtInferError>;

    /// SLANet 专有：解构双 3D f32 输出（`bbox_preds [B,S,8]` + `structure_logits [B,S,V]`），
    /// 按 ONNX 声明顺序返回。
    fn infer_dual_array3(&mut self, input: &Array4<f32>)
           -> Result<(Array3<f32>, Array3<f32>), OrtInferError>;

    /// `Array4` 输入 → 2D `i64` 输出（公式识别的 token 序列口径）。
    ///
    /// 注意：`core-onnx-infer` 的公开原语只暴露 `f32` 抽取通道；若模型输出张量是
    /// `INT64`，原语层会显式报错（`Cannot extract Tensor<f32> from Tensor<i64>`），
    /// 本方法不做静默吞错。
    fn infer_array2_i64(&mut self, input: &Array4<f32>) -> Result<Array2<i64>, OrtInferError>;
}

impl OrtInferExt for OrtInfer {
    fn infer_array4(&mut self, input: &Array4<f32>) -> Result<Array4<f32>, OrtInferError> {
        let data = owned_or_borrowed(input);
        // 闭包返回 `Result`，原语会再包一层；此处拍平，不静默吞错。
        let result = self.infer_f32_view(input.shape(), data.as_ref(), |shape, out| {
            if shape.len() != 4 {
                return Err(OrtInferError::InvalidInput(format!(
                    "expected 4D output, got shape {shape:?}"
                )));
            }
            Array4::from_shape_vec(dim4(shape), out.to_vec()).map_err(|err| {
                OrtInferError::InvalidInput(format!("output 4D shape mismatch: {err}"))
            })
        })?;
        result
    }

    fn infer_array3(&mut self, input: &Array4<f32>) -> Result<Array3<f32>, OrtInferError> {
        let data = owned_or_borrowed(input);
        let result = self.infer_f32_view(input.shape(), data.as_ref(), |shape, out| {
            if shape.len() != 3 {
                return Err(OrtInferError::InvalidInput(format!(
                    "expected 3D output, got shape {shape:?}"
                )));
            }
            Array3::from_shape_vec(dim3(shape), out.to_vec()).map_err(|err| {
                OrtInferError::InvalidInput(format!("output 3D shape mismatch: {err}"))
            })
        })?;
        result
    }

    fn infer_scale_aware_array2(
        &mut self,
        image_input: &Array4<f32>,
        orig_shape: (f32, f32),
    ) -> Result<Array2<f32>, OrtInferError> {
        let (orig_w, orig_h) = orig_shape;
        if orig_w <= 0.0 || orig_h <= 0.0 {
            return Err(OrtInferError::InvalidInput(format!(
                "invalid original shape {orig_shape:?} for scale-aware inference"
            )));
        }

        let img_shape = image_input.shape();
        if img_shape.len() != 4 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 4D image input, got shape {img_shape:?}"
            )));
        }
        let target_h = img_shape[2] as f32;
        let target_w = img_shape[3] as f32;
        if target_h <= 0.0 || target_w <= 0.0 {
            return Err(OrtInferError::InvalidInput(format!(
                "invalid target shape ({target_w}, {target_h})"
            )));
        }
        let scale_h = target_h / orig_h;
        let scale_w = target_w / orig_w;

        let model_name = self.model_name().to_string();
        let declared_names: Vec<String> = self.input_names().to_vec();

        let image_name = declared_names
            .iter()
            .find(|name| name.contains("image"))
            .or_else(|| declared_names.first())
            .map(String::as_str)
            .ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no input tensors".into(),
            })?;

        let image_data = owned_or_borrowed(image_input);
        let im_shape: [f32; 2] = [target_h, target_w];
        let scale_factor: [f32; 2] = [scale_h, scale_w];

        let mut named_inputs: Vec<(&str, &[usize], &[f32])> =
            vec![(image_name, img_shape, image_data.as_ref())];

        if let Some(name) = declared_names.iter().find(|name| name.contains("im_shape")) {
            named_inputs.push((name.as_str(), &[1, 2], im_shape.as_slice()));
            tracing::debug!(input = %name, "PP-DocLayout im_shape 输入已挂载");
        }
        if let Some(name) = declared_names.iter().find(|name| name.contains("scale")) {
            named_inputs.push((name.as_str(), &[1, 2], scale_factor.as_slice()));
            tracing::debug!(input = %name, "PP-DocLayout scale_factor 输入已挂载");
        }

        let result = self.infer_multi_f32_view(&named_inputs, |outputs| {
            let (_, shape, data) = *outputs.first().ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session returned no output tensors".into(),
            })?;
            if shape.len() != 2 {
                return Err(OrtInferError::InvalidInput(format!(
                    "expected 2D output, got shape {shape:?}"
                )));
            }
            Array2::from_shape_vec((shape[0] as usize, shape[1] as usize), data.to_vec())
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!("output 2D shape mismatch: {err}"))
                })
        })?;
        result
    }

    fn infer_dual_array3(&mut self, input: &Array4<f32>)
                        -> Result<(Array3<f32>, Array3<f32>), OrtInferError> {
        let model_name = self.model_name().to_string();
        let input_name = primary_input_name(self.input_names()).to_string();
        let data = owned_or_borrowed(input);

        let result = self.infer_multi_f32_view(&[(&input_name, input.shape(), data.as_ref())], |outputs| {
            let mut iter = outputs.iter();
            let (first_name, first_shape, first_data) = *iter.next().ok_or_else(|| {
                OrtInferError::Inference {
                    model_name: model_name.clone(),
                    context: "session returned no output tensors".to_string(),
                }
            })?;
            let (_second_name, second_shape, second_data) = *iter.next().ok_or_else(|| {
                OrtInferError::Inference {
                    model_name: model_name.clone(),
                    context: format!(
                        "expected at least 2 output tensors for SLANet, got 1 ('{first_name}')"
                    ),
                }
            })?;

            if first_shape.len() != 3 || second_shape.len() != 3 {
                return Err(OrtInferError::InvalidInput(format!(
                    "expected two 3D outputs, got shapes {first_shape:?} and {second_shape:?}"
                )));
            }

            let arr0 = Array3::from_shape_vec(dim3(first_shape), first_data.to_vec())
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!("first output 3D shape mismatch: {err}"))
                })?;
            let arr1 = Array3::from_shape_vec(dim3(second_shape), second_data.to_vec())
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!("second output 3D shape mismatch: {err}"))
                })?;

            Ok((arr0, arr1))
        })?;
        result
    }

    fn infer_array2_i64(&mut self, input: &Array4<f32>) -> Result<Array2<i64>, OrtInferError> {
        let data = owned_or_borrowed(input);
        let result = self.infer_f32_view(input.shape(), data.as_ref(), |shape, out| {
            if shape.len() != 2 {
                return Err(OrtInferError::InvalidInput(format!(
                    "expected 2D output, got shape {shape:?}"
                )));
            }
            Array2::from_shape_vec(
                (shape[0] as usize, shape[1] as usize),
                out.iter().map(|&value| value as i64).collect(),
            )
            .map_err(|err| {
                OrtInferError::InvalidInput(format!("output 2D i64 shape mismatch: {err}"))
            })
        })?;
        result
    }
}

/// 连续布局直接借用调用方缓冲，非连续才退化为一次拷贝（绝不无条件 `to_vec`）。
fn owned_or_borrowed(input: &Array4<f32>) -> Cow<'_, [f32]> {
    match input.as_slice() {
        Some(slice) => Cow::Borrowed(slice),
        None => Cow::Owned(input.iter().copied().collect()),
    }
}

/// 主输入名：与 `core-onnx-infer` 内部口径一致，缺失时退化为 `"x"`。
fn primary_input_name(names: &[String]) -> &str {
    names.first().map(String::as_str).unwrap_or("x")
}

/// 3D shape 校验后转成 ndarray 维度元组。
fn dim3(shape: &[i64]) -> (usize, usize, usize) {
    (shape[0] as usize, shape[1] as usize, shape[2] as usize)
}

/// 4D shape 校验后转成 ndarray 维度元组。
fn dim4(shape: &[i64]) -> (usize, usize, usize, usize) {
    (shape[0] as usize, shape[1] as usize, shape[2] as usize, shape[3] as usize)
}