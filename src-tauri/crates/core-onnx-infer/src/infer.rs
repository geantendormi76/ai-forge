//! ONNX 推理原语。
//!
//! 分组：
//! - **零拷贝通用原语**：[`OrtInfer::infer_f32_view`] / [`OrtInfer::infer_multi_f32_view`]：
//!   输入走 `TensorRef::from_array_view`（借用调用方缓冲），输出以 `&[i64]` + `&[f32]`
//!   切片直接交给回调，全程不做输入/输出的堆分配与拷贝；
//! - **下游兼容入口**：[`OrtInfer::new`] / [`OrtInfer::new_auto`] / [`OrtInfer::new_with_config`] /
//!   [`OrtInfer::infer_array4`] / [`OrtInfer::infer_array3`] / [`OrtInfer::infer_dual_array3`] /
//!   [`OrtInfer::infer_array2_i64`] / [`OrtInfer::infer_scale_aware_array2`]：
//!   签名与升级前保持一致，内部已零拷贝化并消灭全部裸 `unwrap()`；
//! - **热身**：[`OrtInfer::warmup_zeros`]，规避首帧 cuDNN/JIT 算子寻优抖动。
//!
//! 设备语义分工（不撒谎原则）：
//! - [`OrtInfer::new`]：显式设备串；`None` 走 [`OrtSessionConfig::default`]（声明式，不探测硬件）；
//! - [`OrtInfer::new_auto`]：探测真实硬件，GPU 不可用就落 CPU，且 GPU 会话创建失败时
//!   显式重试一次 CPU，保证普通笔记本不闪退。

use std::borrow::Cow;
use std::path::Path;
use std::sync::Mutex;

use ndarray::{Array2, Array3, Array4, ArrayView3};
use ort::session::{Session, SessionOutputs};
use ort::value::TensorRef;

use crate::config::{OrtExecutionProvider, OrtSessionConfig, parse_device_config};
use crate::errors::OrtInferError;

/// 全局 GPU 会话加载闸门。
///
/// 多个模型（det / rec / cls / 版面 / 表格 / 超分）在启动期可能被不同线程并发加载，而 CUDA /
/// TensorRT / DirectML 的 EP 初始化会争抢同一份 GPU 上下文与 cudnn handle —— 并发提交会话偶发
/// `cudaErrorContextIsDestroyed` / 显存峰值翻倍。纯 CPU 会话不参与加锁，避免无谓串行。
static GPU_SESSION_GUARD: Mutex<()> = Mutex::new(());

/// 一条 ONNX 会话 + 它的元信息。
pub struct OrtInfer {
    session: Session,
    /// 从模型文件名提取的名字（用于日志与错误上下文）。
    model_name: String,
    input_names: Vec<String>,
    output_names: Vec<String>,
    configured_providers: Vec<OrtExecutionProvider>,
}

impl OrtInfer {
    /// 以设备串创建设备会话（`device_override = None` 时走 [`OrtSessionConfig::default`]）。
    ///
    /// 严格语义：要 CUDA 而环境不具备时，由会话创建阶段显式返回错误，不做静默降级。
    pub fn new(model_path: &Path, device_override: Option<&str>) -> Result<Self, OrtInferError> {
        let config = match device_override {
            Some(device) => parse_device_config(device)?,
            None => OrtSessionConfig::default(),
        };
        Self::new_with_config(model_path, config)
    }

    /// 硬件自适应入口：探测不到 GPU 就落 CPU；GPU 会话创建失败再显式用 CPU 重试一次。
    ///
    /// 用于「普通笔记本不能闪退」的商业适配场景。两次失败时返回**第二次（CPU）**的错误，
    /// 因为那才是调用方真正请求的能力。
    pub fn new_auto(model_path: &Path) -> Result<Self, OrtInferError> {
        let config = OrtSessionConfig::auto_detect();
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
                    "GPU 会话创建失败，显式改用 CPU EP 重试一次"
                );
                Self::new_with_config(model_path, OrtSessionConfig::for_cpu())
            }
            Err(err) => Err(err),
        }
    }

    /// 以显式配置创建会话（预设 / 手工配置都走这里）。
    pub fn new_with_config(
        model_path: &Path,
        config: OrtSessionConfig,
    ) -> Result<Self, OrtInferError> {
        let mut builder = config.build_session_builder()?;
        let needs_gpu_guard = config
            .execution_providers
            .iter()
            .any(|provider| provider.is_gpu());

        let session = {
            // 非纯 CPU 会话才加锁；guard 在本块结束时释放（即会话提交完成之后）。
            let _gpu_guard = needs_gpu_guard.then(|| {
                tracing::debug!(
                    model = %model_path.display(),
                    "acquiring global GPU session guard"
                );
                GPU_SESSION_GUARD
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            });

            builder
                .commit_from_file(model_path)
                .map_err(|err| OrtInferError::ModelLoad {
                    path: model_path.to_string_lossy().into_owned(),
                    context: format!("commit_from_file failed: {err}"),
                })?
        };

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
            "ONNX session created"
        );

        Ok(Self {
            session,
            model_name,
            input_names,
            output_names,
            configured_providers: config.execution_providers,
        })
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

    /// 本会话实际请求的 EP 列表。
    pub fn configured_providers(&self) -> &[OrtExecutionProvider] {
        &self.configured_providers
    }

    /// 单输入 / 首输出零拷贝推理。
    pub fn infer_f32_view<R, F>(
        &mut self,
        shape: &[usize],
        data: &[f32],
        consumer: F,
    ) -> Result<R, OrtInferError>
    where
        F: FnOnce(&[i64], &[f32]) -> R,
    {
        let Self {
            session,
            model_name,
            input_names,
            output_names,
            ..
        } = self;

        let input_name = primary_name(input_names);
        let output_name =
            primary_name_strict(output_names).ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            })?;

        let input = TensorRef::from_array_view((shape, data)).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create zero-copy input tensor view (shape={shape:?}, len={}): {err}",
                data.len()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => input])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        let (output_shape, output_data) = first_f32_output(&outputs, output_name, model_name)?;
        Ok(consumer(output_shape, output_data))
    }

    /// 多输入 / 多输出零拷贝推理（支撑 PP-DocLayout 的 image/im_shape/scale 三输入口径）。
    pub fn infer_multi_f32_view<R, F>(
        &mut self,
        inputs: &[(&str, &[usize], &[f32])],
        consumer: F,
    ) -> Result<R, OrtInferError>
    where
        F: FnOnce(&[(&str, &[i64], &[f32])]) -> R,
    {
        let Self {
            session, model_name, ..
        } = self;

        if inputs.is_empty() {
            return Err(OrtInferError::InvalidInput(
                "infer_multi_f32_view requires at least one input tensor".into(),
            ));
        }

        let mut tensors: Vec<TensorRef<'_, f32>> = Vec::with_capacity(inputs.len());
        for (name, shape, data) in inputs {
            tensors.push(TensorRef::from_array_view((*shape, *data)).map_err(|err| {
                OrtInferError::InvalidInput(format!(
                    "failed to create zero-copy input tensor view for '{name}' (shape={shape:?}, len={}): {err}",
                    data.len()
                ))
            })?);
        }

        let named_inputs: Vec<(Cow<'_, str>, ort::session::SessionInputValue<'_>)> = inputs
            .iter()
            .zip(tensors.iter())
            .map(|((name, _, _), tensor)| {
                (
                    Cow::Borrowed(*name),
                    ort::session::SessionInputValue::from(tensor.view()),
                )
            })
            .collect();

        let outputs = session
            .run(named_inputs)
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run (multi-input) failed: {err}"),
            })?;

        let values: Vec<(&str, ort::value::ValueRef<'_, ort::value::DynValueTypeMarker>)> =
            outputs.iter().collect();
        if values.is_empty() {
            return Err(OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session returned no output tensors".into(),
            });
        }

        let mut extracted: Vec<(&str, &[i64], &[f32])> = Vec::with_capacity(values.len());
        for (name, value) in &values {
            let (shape, data) = value
                .try_extract_tensor::<f32>()
                .map_err(|err| OrtInferError::Inference {
                    model_name: model_name.clone(),
                    context: format!("failed to extract f32 tensor for output '{name}': {err}"),
                })?;
            let shape: &[i64] = shape;
            extracted.push((name, shape, data));
        }

        Ok(consumer(&extracted))
    }

    /// 按给定 shape 跑一次零张量热身（首帧 cuDNN / JIT 算子寻优只在热身里付一次）。
    pub fn warmup_zeros(&mut self, shape: &[usize]) -> Result<(), OrtInferError> {
        if shape.is_empty() {
            return Err(OrtInferError::InvalidInput(
                "warmup shape must have at least one dimension".into(),
            ));
        }
        let elements = shape.iter().product::<usize>();
        let zeros = vec![0.0_f32; elements];
        self.infer_f32_view(shape, &zeros, |_shape, _data| ())
    }

    /// `Array4` 输入 → `Array4` 输出（超分 / DB 检测口径）。
    pub fn infer_array4(&mut self, input: &Array4<f32>) -> Result<Array4<f32>, OrtInferError> {
        let Self {
            session,
            model_name,
            input_names,
            output_names,
            ..
        } = self;

        let input_name = primary_name(input_names);
        let output_name =
            primary_name_strict(output_names).ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            })?;

        let data: Cow<'_, [f32]> = owned_or_borrowed(input);
        let tensor = TensorRef::from_array_view((input.shape(), data.as_ref())).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create input tensor view (shape={:?}): {err}",
                input.shape()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => tensor])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        let (shape, data) = first_f32_output(&outputs, output_name, model_name)?;
        if shape.len() != 4 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 4D output from '{model_name}', got shape {shape:?}"
            )));
        }
        Array4::from_shape_vec(
            (
                shape[0] as usize,
                shape[1] as usize,
                shape[2] as usize,
                shape[3] as usize,
            ),
            data.to_vec(),
        )
        .map_err(|err| OrtInferError::InvalidInput(format!("output 4D shape mismatch: {err}")))
    }

    /// `Array4` 输入 → 3D 输出零拷贝视图回调（OCR 识别流，省掉 CTC 前的大拷贝）。
    pub fn infer_array3_view<R, F>(
        &mut self,
        input: &Array4<f32>,
        consumer: F,
    ) -> Result<R, OrtInferError>
    where
        F: FnOnce(ArrayView3<'_, f32>) -> R,
    {
        let Self {
            session,
            model_name,
            input_names,
            output_names,
            ..
        } = self;

        let input_name = primary_name(input_names);
        let output_name =
            primary_name_strict(output_names).ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            })?;

        let data: Cow<'_, [f32]> = owned_or_borrowed(input);
        let tensor = TensorRef::from_array_view((input.shape(), data.as_ref())).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create input tensor view (shape={:?}): {err}",
                input.shape()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => tensor])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        let (shape, data) = first_f32_output(&outputs, output_name, model_name)?;
        if shape.len() != 3 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 3D output from '{model_name}', got shape {shape:?}"
            )));
        }
        let view = ArrayView3::from_shape(
            (shape[0] as usize, shape[1] as usize, shape[2] as usize),
            data,
        )
        .map_err(|err| OrtInferError::InvalidInput(format!("output 3D shape mismatch: {err}")))?;
        Ok(consumer(view))
    }

    /// `Array4` 输入 → 拥有所有权的 3D 输出（CRNN 识别口径）。
    pub fn infer_array3(&mut self, input: &Array4<f32>) -> Result<Array3<f32>, OrtInferError> {
        self.infer_array3_view(input, |view| view.to_owned())
    }

    /// SLANet 专有：解构双 3D f32 输出（`bbox_preds [B,S,8]` + `structure_logits [B,S,V]`）。
    pub fn infer_dual_array3(
        &mut self,
        input: &Array4<f32>,
    ) -> Result<(Array3<f32>, Array3<f32>), OrtInferError> {
        let Self {
            session,
            model_name,
            input_names,
            ..
        } = self;

        let input_name = primary_name(input_names);
        let data: Cow<'_, [f32]> = owned_or_borrowed(input);
        let tensor = TensorRef::from_array_view((input.shape(), data.as_ref())).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create input tensor view (shape={:?}): {err}",
                input.shape()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => tensor])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        // 双输出必须按 ONNX 声明顺序取，因此直接走迭代器；
        // 不用 `Vec` 中转是因为 `ValueRef` 不是 `Copy`，索引取值会触发 move 错误。
        let mut iter = outputs.iter();
        let (first_name, first_value) = iter.next().ok_or_else(|| OrtInferError::Inference {
            model_name: model_name.clone(),
            context: "session returned no output tensors".to_string(),
        })?;
        let (second_name, second_value) = iter.next().ok_or_else(|| OrtInferError::Inference {
            model_name: model_name.clone(),
            context: format!(
                "expected at least 2 output tensors for SLANet, got 1 ('{first_name}')"
            ),
        })?;

        let (shape0, data0) = first_value.try_extract_tensor::<f32>().map_err(|err| {
            OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!(
                    "failed to extract first f32 tensor for output '{first_name}': {err}"
                ),
            }
        })?;
        let (shape1, data1) = second_value.try_extract_tensor::<f32>().map_err(|err| {
            OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!(
                    "failed to extract second f32 tensor for output '{second_name}': {err}"
                ),
            }
        })?;
        let shape0: &[i64] = shape0;
        let shape1: &[i64] = shape1;

        if shape0.len() != 3 || shape1.len() != 3 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected two 3D outputs from '{model_name}', got shapes {shape0:?} and {shape1:?}"
            )));
        }

        let arr0 = Array3::from_shape_vec(dim3(shape0), data0.to_vec()).map_err(|err| {
            OrtInferError::InvalidInput(format!("first output 3D shape mismatch: {err}"))
        })?;
        let arr1 = Array3::from_shape_vec(dim3(shape1), data1.to_vec()).map_err(|err| {
            OrtInferError::InvalidInput(format!("second output 3D shape mismatch: {err}"))
        })?;

        Ok((arr0, arr1))
    }

    /// `Array4` 输入 → 2D `i64` 输出（公式识别的 token 序列口径）。
    pub fn infer_array2_i64(&mut self, input: &Array4<f32>) -> Result<Array2<i64>, OrtInferError> {
        let Self {
            session,
            model_name,
            input_names,
            output_names,
            ..
        } = self;

        let input_name = primary_name(input_names);
        let output_name =
            primary_name_strict(output_names).ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            })?;

        let data: Cow<'_, [f32]> = owned_or_borrowed(input);
        let tensor = TensorRef::from_array_view((input.shape(), data.as_ref())).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create input tensor view (shape={:?}): {err}",
                input.shape()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => tensor])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        let value = outputs
            .get(output_name)
            .ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("output tensor '{output_name}' missing from session outputs"),
            })?;

        let (shape, data) = value
            .try_extract_tensor::<i64>()
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("failed to extract i64 tensor for output '{output_name}': {err}"),
            })?;

        if shape.len() != 2 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 2D i64 output from '{model_name}', got shape {shape:?}"
            )));
        }
        Array2::from_shape_vec((shape[0] as usize, shape[1] as usize), data.to_vec()).map_err(
            |err| OrtInferError::InvalidInput(format!("output 2D i64 shape mismatch: {err}")),
        )
    }

    /// PP-DocLayout 专有：`image` + 可选 `im_shape` / `scale_factor` 三输入 → 2D 输出。
    ///
    /// 输入名按「含 `image` / `im_shape` / `scale` 子串」在真实声明名里匹配；
    /// 匹配不到就只用主输入，**不猜**张量顺序。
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

        let Self {
            session,
            model_name,
            input_names,
            output_names,
            ..
        } = self;

        let image_name = input_names
            .iter()
            .find(|name| name.contains("image"))
            .or_else(|| input_names.first())
            .map(String::as_str)
            .ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no input tensors".into(),
            })?;

        let image_data: Cow<'_, [f32]> = owned_or_borrowed(image_input);
        let image_tensor =
            TensorRef::from_array_view((img_shape, image_data.as_ref())).map_err(|err| {
                OrtInferError::InvalidInput(format!(
                    "failed to create image input tensor view (shape={img_shape:?}): {err}"
                ))
            })?;

        let im_shape: [f32; 2] = [target_h, target_w];
        let scale_factor: [f32; 2] = [scale_h, scale_w];

        let mut tensor_slots: Vec<TensorRef<'_, f32>> = Vec::with_capacity(3);
        tensor_slots.push(image_tensor);

        if let Some(name) = input_names.iter().find(|name| name.contains("im_shape")) {
            let tensor = TensorRef::from_array_view(([1usize, 2], im_shape.as_slice()))
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!(
                        "failed to create im_shape input tensor view: {err}"
                    ))
                })?;
            tensor_slots.push(tensor);
            tracing::debug!(input = %name, "PP-DocLayout im_shape 输入已挂载");
        }

        if let Some(name) = input_names.iter().find(|name| name.contains("scale")) {
            let tensor = TensorRef::from_array_view(([1usize, 2], scale_factor.as_slice()))
                .map_err(|err| {
                    OrtInferError::InvalidInput(format!(
                        "failed to create scale_factor input tensor view: {err}"
                    ))
                })?;
            tensor_slots.push(tensor);
            tracing::debug!(input = %name, "PP-DocLayout scale_factor 输入已挂载");
        }

        let named_inputs: Vec<(Cow<'_, str>, ort::session::SessionInputValue<'_>)> = vec![
            (Cow::Borrowed(image_name), ort::session::SessionInputValue::from(tensor_slots[0].view())),
        ]
        .into_iter()
        .chain(
            input_names
                .iter()
                .zip(tensor_slots.iter().skip(1))
                .map(|(name, tensor)| {
                    (
                        Cow::Borrowed(name.as_str()),
                        ort::session::SessionInputValue::from(tensor.view()),
                    )
                }),
        )
        .collect();

        let outputs = session
            .run(named_inputs)
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("scale-aware session.run failed: {err}"),
            })?;

        let output_name =
            primary_name_strict(output_names).ok_or_else(|| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            })?;
        let (shape, data) = first_f32_output(&outputs, output_name, model_name)?;
        if shape.len() != 2 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 2D output from '{model_name}', got shape {shape:?}"
            )));
        }
        Array2::from_shape_vec((shape[0] as usize, shape[1] as usize), data.to_vec()).map_err(
            |err| OrtInferError::InvalidInput(format!("output 2D shape mismatch: {err}")),
        )
    }
}

fn primary_name(names: &[String]) -> &str {
    names.first().map(String::as_str).unwrap_or("x")
}

fn primary_name_strict(names: &[String]) -> Option<&str> {
    names
        .first()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
}

/// 连续布局直接借用调用方缓冲，非连续才退化为一次拷贝（绝不无条件 `to_vec`）。
fn owned_or_borrowed(input: &Array4<f32>) -> Cow<'_, [f32]> {
    match input.as_slice() {
        Some(slice) => Cow::Borrowed(slice),
        None => Cow::Owned(input.iter().copied().collect()),
    }
}

/// 3D shape 校验后转成 ndarray 维度元组。
fn dim3(shape: &[i64]) -> (usize, usize, usize) {
    (shape[0] as usize, shape[1] as usize, shape[2] as usize)
}

/// 取首个（约定唯一的）f32 输出，返回零拷贝的 shape / data 切片。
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
    let (shape, data) = value
        .try_extract_tensor::<f32>()
        .map_err(|err| OrtInferError::Inference {
            model_name: model_name.to_string(),
            context: format!("failed to extract f32 tensor for output '{output_name}': {err}"),
        })?;
    let shape: &[i64] = shape;
    Ok((shape, data))
}