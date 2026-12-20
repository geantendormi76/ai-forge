//! 原生 `INT64` 抽取会话：输出张量为 `i64` 的模型（如 PP-FormulaNet-S 的
//! `fetch_name_0` INT64 [B,S]）专用推理入口。
//!
//! 为什么单独做一层：`core-onnx-infer` 的公开原语只暴露 `f32` 抽取通道，
//! 对 `INT64` 输出会显式报 `Cannot extract Tensor<f32> from Tensor<i64>`。
//! 本模块基于 [`OrtSessionConfig::build_session_builder`]（内部共享 `vne-sdk`
//! 的 `OnceLock` 进程级运行时）自建 [`ort::session::Session`]，原生调用
//! `try_extract_tensor::<i64>()` 返回 `Array2<i64>`——`vne-sdk` 零改动。
//!
//! 设备探测语义与 [`crate::open_session_auto`] 对齐：探测不到可用 GPU 就显式落
//! CPU；GPU 会话创建失败再显式用 CPU 重试一次，绝不静默兜底。
//! 注意：控制流类公式模型（含 if/loop 子图）应传 `for_control_flow_config()`
//! 走纯 CPU 分区；本模块不加 `vne-sdk` 私有的 GPU 会话闸门，调用方需知悉该边界。

use std::path::Path;

use core_onnx_infer::{OrtInferError, OrtSessionConfig};
use ndarray::{Array2, Array4};
use ort::session::{Session, SessionOutputs};
use ort::value::TensorRef;

/// 单输入 / 首输出 `i64` 会话：输入 `Array4<f32>`，输出 `Array2<i64>`。
pub struct OrtI64Infer {
    session: Session,
    model_name: String,
    input_names: Vec<String>,
    output_names: Vec<String>,
}

impl OrtI64Infer {
    /// 以显式配置创建 `i64` 会话（EP 挂载失败一律返回错误，绝不静默回退）。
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
            "ONNX i64 session created"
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
                    "GPU i64 会话创建失败，显式改用 CPU EP 重试一次"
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

    /// `Array4<f32>` 输入 → 2D `Array2<i64>` 首输出（公式 token 序列口径）。
    ///
    /// 输出 dtype 或维度不符时显式报错，绝不静默吞错或降级到 f32 通道。
    pub fn infer_array2_i64(&mut self, input: &Array4<f32>) -> Result<Array2<i64>, OrtInferError> {
        let Self {
            session,
            model_name,
            input_names,
            output_names,
        } = self;

        let input_name = primary_name(input_names);
        let output_name = primary_name_strict(output_names).ok_or_else(|| {
            OrtInferError::Inference {
                model_name: model_name.clone(),
                context: "session exposes no output tensors".into(),
            }
        })?;

        // 连续布局直接借用调用方缓冲，非连续才退化为一次拷贝。
        let data = match input.as_slice() {
            Some(slice) => std::borrow::Cow::Borrowed(slice),
            None => std::borrow::Cow::Owned(input.iter().copied().collect::<Vec<f32>>()),
        };

        let tensor = TensorRef::from_array_view((input.shape(), data.as_ref())).map_err(|err| {
            OrtInferError::InvalidInput(format!(
                "failed to create zero-copy input tensor view (shape={:?}, len={}): {err}",
                input.shape(),
                data.len()
            ))
        })?;

        let outputs = session
            .run(ort::inputs![input_name => tensor])
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.clone(),
                context: format!("session.run failed: {err}"),
            })?;

        let (shape, data) = first_i64_output(&outputs, output_name, model_name)?;
        if shape.len() != 2 {
            return Err(OrtInferError::InvalidInput(format!(
                "expected 2D i64 output from '{model_name}', got shape {shape:?}"
            )));
        }

        Array2::from_shape_vec(
            (shape[0] as usize, shape[1] as usize),
            data.to_vec(),
        )
        .map_err(|err| {
            OrtInferError::InvalidInput(format!("output 2D i64 shape mismatch: {err}"))
        })
    }
}

/// 取首个（约定唯一的）i64 输出，返回零拷贝的 shape / data 切片。
fn first_i64_output<'o>(
    outputs: &'o SessionOutputs<'_>,
    output_name: &str,
    model_name: &str,
) -> Result<(&'o [i64], &'o [i64]), OrtInferError> {
    let value = outputs
        .get(output_name)
        .ok_or_else(|| OrtInferError::Inference {
            model_name: model_name.to_string(),
            context: format!("output tensor '{output_name}' missing from session outputs"),
        })?;
    let (shape, data) =
        value
            .try_extract_tensor::<i64>()
            .map_err(|err| OrtInferError::Inference {
                model_name: model_name.to_string(),
                context: format!("failed to extract i64 tensor for output '{output_name}': {err}"),
            })?;
    let shape: &[i64] = shape;
    Ok((shape, data))
}

/// 主输入名：与 `core-onnx-infer` 内部口径一致，缺失时退化为 `"x"`。
fn primary_name(names: &[String]) -> &str {
    names.first().map(String::as_str).unwrap_or("x")
}

fn primary_name_strict(names: &[String]) -> Option<&str> {
    names
        .first()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
}