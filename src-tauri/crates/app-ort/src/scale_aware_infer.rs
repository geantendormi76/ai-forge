//! 尺度感知多输入推理会话（PP-DocLayoutV3 系版面模型专用）。
//!
//! 为什么必须自建会话（实测依据）：`PP-DocLayoutV3.onnx` 的输出是混合 dtype——
//! `fetch_name_0` f32 `[300,7]`（版面积分张量）+ `fetch_name_1` i32 `[1]` +
//! `fetch_name_2` i32 `[300,200,200]`；而 `core-onnx-infer` 的公开原语
//! `infer_multi_f32_view` 会把**所有**输出强制按 f32 抽取，遇到 i32 输出必报
//! `Cannot extract Tensor<f32> from Tensor<i32>`。本模块仿 [`crate::OrtI64Infer`]
//! 的既有模式自建 [`ort::session::Session`]，只抽取首个输出（f32），`vne-sdk` 零改动。
//!
//! 设备探测语义与 [`crate::open_session_auto`] 对齐：探测不到可用 GPU 就显式落
//! CPU；GPU 会话创建失败再显式用 CPU 重试一次。注意：本模块不加 `vne-sdk` 私有的
//! GPU 会话闸门（[`OrtI64Infer`] 同口径），调用方需知悉该边界。

use std::path::Path;

use core_onnx_infer::{parse_device_config, OrtInferError, OrtSessionConfig};
use ndarray::{Array2, Array4};
use ort::session::{Session, SessionOutputs};
use ort::value::TensorRef;

/// 三输入（`image` / `im_shape` / `scale_factor`）→ 首输出 f32 2D 张量的会话。
pub struct OrtScaleAwareInfer {
    session: Session,
    model_name: String,
    input_names: Vec<String>,
    output_names: Vec<String>,
}

impl OrtScaleAwareInfer {
    /// 按设备串或硬件自适应创建会话：`device_override = None` 走 [`crate::open_session_auto`]
    /// 同款探测语义；显式设备串走 `parse_device_config`（与 `OrtInfer::new` 同口径）。
    pub fn open(model_path: &Path, device_override: Option<&str>) -> Result<Self, OrtInferError> {
        match device_override {
            Some(device) => Self::new_with_config(model_path, parse_device_config(device)?),
            None => Self::open_auto(model_path),
        }
    }

    /// 以显式配置创建会话（EP 挂载失败一律返回错误，绝不静默回退）。
    pub fn new_with_config(
        model_path: &Path,
        config: OrtSessionConfig,
    ) -> Result<Self, OrtInferError> {
        let mut builder = config.build_session_builder()?;

        let session = builder
            .commit_from_file(model_path)
            .map_err(|err| OrtInferError::ModelLoad {
                path: model_path.to_string_lossy().into_owned(),
                context: format!("commit_from_file failed: {err}"),
            })?;

        let model_name = model_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| model_path.to_string_lossy().into_owned());
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|input| input.name().to_string())
            .collect();
        let output_names: Vec<String> = session
            .outputs()
            .iter()
            .map(|output| output.name().to_string())
            .collect();

        tracing::info!(
            model = %model_name,
            path = %model_path.display(),
            providers = ?config.execution_providers,
            inputs = ?input_names,
            outputs = ?output_names,
            "ONNX scale-aware session created"
        );

        Ok(Self {
            session,
            model_name,
            input_names,
            output_names,
        })
    }

    /// 硬件自适应入口：探测真实硬件选 EP；GPU 创建失败显式用 CPU 重试一次。
    pub fn open_auto(model_path: &Path) -> Result<Self, OrtInferError> {
        let config = crate::detect_best_session_config();
        let wants_gpu = config
            .execution_providers
            .iter()
            .any(|provider| provider.is_gpu());

        match Self::new_with_config(model_path, config) {
            Ok(infer) => Ok(infer),
            Err(err) if wants_gpu => {
                tracing::warn!(
                    model = %model_path.display(),
                    error = %err,
                    "GPU scale-aware 会话创建失败，显式改用 CPU EP 重试一次"
                );
                Self::new_with_config(model_path, OrtSessionConfig::for_cpu())
            }
            Err(err) => Err(err),
        }
    }

    /// 模型名（取自文件名主干）。
    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    /// 模型输入名（按 ONNX 声明顺序）。
    pub fn input_names(&self) -> &[String] {
        &self.input_names
    }

    /// 模型输出名（按 ONNX 声明顺序）。
    pub fn output_names(&self) -> &[String] {
        &self.output_names
    }

    /// `image` + 可选 `im_shape` / `scale_factor` 三输入 → 首输出 f32 2D 张量。
    ///
    /// 输入名按「含 `image` / `im_shape` / `scale` 子串」在真实声明名里匹配；
    /// `image` 匹配不到就退回首输入，**不猜**张量顺序。只抽取按声明顺序的
    /// 首个输出，其余混合 dtype 输出一概不碰（它们不是本模型的消费目标）。
    pub fn infer_scale_aware_array2(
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

        let declared_names: Vec<&str> = self.input_names.iter().map(String::as_str).collect();
        let image_name = declared_names
            .iter()
            .find(|name| name.contains("image"))
            .or_else(|| declared_names.first())
            .ok_or_else(|| OrtInferError::Inference {
                model_name: self.model_name.clone(),
                context: "session exposes no input tensors".into(),
            })?;

        // 连续布局直接借用调用方缓冲，非连续才退化为一次拷贝（绝不无条件 `to_vec`）。
        let image_data = match image_input.as_slice() {
            Some(slice) => std::borrow::Cow::Borrowed(slice),
            None => std::borrow::Cow::Owned(image_input.iter().copied().collect::<Vec<f32>>()),
        };

        let mut named_inputs: Vec<(&str, TensorRef<'_, f32>)> =
            vec![(image_name, TensorRef::from_array_view((img_shape, image_data.as_ref())).map_err(
                |err| OrtInferError::InvalidInput(format!(
                    "failed to create zero-copy image input tensor view: {err}"
                )),
            )?)];

        let im_shape: [f32; 2] = [target_h, target_w];
        let scale_factor: [f32; 2] = [scale_w, scale_h];
        if let Some(name) = self.input_names.iter().find(|name| name.contains("im_shape")) {
            let tensor = TensorRef::from_array_view(([1usize, 2], im_shape.as_slice()))
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!("failed to create im_shape tensor: {err}"))
                })?;
            tracing::debug!(input = %name, "PP-DocLayout im_shape 输入已挂载");
            named_inputs.push((name.as_str(), tensor));
        }
        if let Some(name) = self.input_names.iter().find(|name| name.contains("scale")) {
            let tensor = TensorRef::from_array_view(([1usize, 2], scale_factor.as_slice()))
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!("failed to create scale_factor tensor: {err}"))
                })?;
            tracing::debug!(input = %name, "PP-DocLayout scale_factor 输入已挂载");
            named_inputs.push((name.as_str(), tensor));
        }

        let run_inputs: Vec<(std::borrow::Cow<'_, str>, ort::session::SessionInputValue<'_>)> =
            named_inputs
                .iter()
                .map(|(name, tensor)| {
                    (
                        std::borrow::Cow::Borrowed(*name),
                        ort::session::SessionInputValue::from(tensor.view()),
                    )
                })
                .collect();
        let outputs = self
            .session
            .run(run_inputs)
            .map_err(|err| OrtInferError::Inference {
                model_name: self.model_name.clone(),
                context: format!("session.run (scale-aware) failed: {err}"),
            })?;

        let first_output_name = self.output_names.first().cloned().ok_or_else(|| {
            OrtInferError::Inference {
                model_name: self.model_name.clone(),
                context: "session exposes no output tensors".into(),
            }
        })?;
        let (shape, data) = first_f32_output(&outputs, &first_output_name, &self.model_name)?;
        if shape.len() != 2 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 2D output from '{first_output_name}', got shape {shape:?}"
            )));
        }

        Array2::from_shape_vec(
            (shape[0] as usize, shape[1] as usize),
            data.to_vec(),
        )
        .map_err(|err| {
            OrtInferError::InvalidInput(format!("output 2D f32 shape mismatch: {err}"))
        })
    }
}

/// 抽取按声明顺序的首个输出为 f32；dtype 不符时显式报错，绝不静默降级。
fn first_f32_output<'o>(
    outputs: &'o SessionOutputs<'_>,
    output_name: &str,
    model_name: &str,
) -> Result<(&'o [i64], &'o [f32]), OrtInferError> {
    let value = outputs
        .get(output_name)
        .ok_or_else(|| OrtInferError::Inference {
            model_name: model_name.to_string(),
            context: format!("output tensor '{output_name}' missing from session outputs"),
        })?;
    let (shape, data) =
        value
            .try_extract_tensor::<f32>()
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.to_string(),
                context: format!("failed to extract f32 tensor for output '{output_name}': {err}"),
            })?;
    let shape: &[i64] = shape;
    Ok((shape, data))
}