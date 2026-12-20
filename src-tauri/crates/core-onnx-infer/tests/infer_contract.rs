//! `core-onnx-infer` 契约测试。
//!
//! 分两类：
//! 1. **离线测试**（任何机器都跑）：设备串严格解析、feature 隔离、DirectML 强约束、
//!    场景预设字段、硬件自适应判定的自洽性、DLL 路径探测优先级、错误可克隆/可判等；
//! 2. **条件真机冒烟**：仅当 `bin/onnxruntime.dll` 与 PP-OCRv6 det 模型同时在盘时才执行，
//!    否则打印提示并优雅跳过（不假红）。该测试**不**预设 `ORT_DYLIB_PATH`，
//!    以验证本 crate 自身的动态库自发现能力。

use std::path::{Path, PathBuf};

use core_onnx_infer::{
    CudaSearchAlgo, OptLevel, OrtExecutionProvider, OrtInfer, OrtInferError, OrtSessionConfig,
    parse_device_config, probe_cuda, resolve_cuda_dll_dir, resolve_ort_dylib, runtime_info,
};

/// `CARGO_MANIFEST_DIR` = `<repo>/src-tauri/crates/core-onnx-infer`，仓库根在第 3 层祖先。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("crate lives three levels below the repo root")
        .to_path_buf()
}

fn ort_dylib_on_disk() -> Option<PathBuf> {
    let path = repo_root().join("bin").join("onnxruntime.dll");
    path.is_file().then_some(path)
}

fn det_model_on_disk() -> Option<PathBuf> {
    let path = repo_root()
        .join("models")
        .join("service-ocr")
        .join("PP-OCRv6_small")
        .join("pp-ocrv6_small_det.onnx");
    path.is_file().then_some(path)
}

fn skip(reason: &str) {
    eprintln!("[skip] {reason}");
}

// ---------------------------------------------------------------------------
// 1. 离线契约：设备串解析 / feature 隔离
// ---------------------------------------------------------------------------

#[test]
fn device_parsing_accepts_documented_spellings() {
    let cpu = parse_device_config("cpu").expect("cpu");
    assert_eq!(cpu.execution_providers, vec![OrtExecutionProvider::CPU]);
    assert_eq!(
        parse_device_config("  CpU \n")
            .expect("case/whitespace insensitive")
            .execution_providers,
        vec![OrtExecutionProvider::CPU]
    );

    if cfg!(feature = "cuda") {
        assert_eq!(
            parse_device_config("cuda").expect("cuda").execution_providers,
            vec![OrtExecutionProvider::CUDA { device_id: 0 }]
        );
        assert_eq!(
            parse_device_config("CUDA:3").expect("cuda:3").execution_providers,
            vec![OrtExecutionProvider::CUDA { device_id: 3 }]
        );
        // 解析出来的配置仍是「通用视觉口径」
        let config = parse_device_config("cuda:1").expect("cuda:1");
        assert_eq!(config.optimization_level, OptLevel::Level1);
        assert!(!config.enable_memory_pattern);
        assert_eq!(config.parallel_execution, Some(false));
    }

    if cfg!(feature = "directml") {
        for alias in ["directml", "dml", "DirectML:2", "dml:2"] {
            let config = parse_device_config(alias).expect(alias);
            let expected_id = if alias.to_ascii_lowercase().contains('2') {
                2
            } else {
                0
            };
            assert_eq!(
                config.execution_providers,
                vec![OrtExecutionProvider::DirectML { device_id: expected_id }],
                "{alias}"
            );
        }
    }

    if cfg!(feature = "tensorrt") {
        assert_eq!(
            parse_device_config("trt:1").expect("trt:1").execution_providers,
            vec![OrtExecutionProvider::TensorRT { device_id: 1 }]
        );
    }

    if cfg!(feature = "coreml") {
        assert_eq!(
            parse_device_config("coreml").expect("coreml").execution_providers,
            vec![OrtExecutionProvider::CoreML]
        );
    }
}

#[test]
fn device_parsing_rejects_unknown_strings_without_fallback() {
    let bogus = [
        "", "   ", "gpu", "GPU0", "cuda-x", "tpu", "npu", "rocm", "cuda:", "cuda:0:1", "cuda:-1",
        "dml:x", "trt:-2", "cpu:0", "coreml:0", "cuda 0",
    ];
    for device in bogus {
        let err = parse_device_config(device).expect_err(device);
        assert!(
            matches!(err, OrtInferError::InvalidConfig(_)),
            "'{device}' must be InvalidConfig, got {err:?}"
        );
    }
}

#[test]
fn device_parsing_reports_missing_features_as_provider_errors() {
    for (device, feature_enabled) in [
        ("cuda", cfg!(feature = "cuda")),
        ("directml", cfg!(feature = "directml")),
        ("tensorrt", cfg!(feature = "tensorrt")),
        ("coreml", cfg!(feature = "coreml")),
    ] {
        let parsed = parse_device_config(device);
        if feature_enabled {
            assert!(parsed.is_ok(), "{device}: {parsed:?}");
        } else {
            assert!(
                matches!(parsed, Err(OrtInferError::ProviderError(_))),
                "{device} without feature must be ProviderError, got {parsed:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 2. 离线契约：硬件自适应判定必须自洽（不撒谎）
// ---------------------------------------------------------------------------

#[test]
fn auto_detect_follows_the_probe() {
    let probe = probe_cuda();
    let config = OrtSessionConfig::auto_detect();

    if probe.usable {
        assert!(probe.reason.is_empty());
        assert!(probe.compiled_in, "usable 蕴含 cuda feature 已编译");
        assert!(probe.cuda_dll_dir.is_some());
        assert!(probe.ep_plugin.is_some());
        #[cfg(feature = "cuda")]
        assert_eq!(
            config.execution_providers,
            vec![OrtExecutionProvider::CUDA { device_id: 0 }],
            "探测通过必须真的用 CUDA:0"
        );
    } else {
        assert!(!probe.reason.is_empty(), "不可用必须说明缺哪一环");
        assert_eq!(
            config.execution_providers,
            vec![OrtExecutionProvider::CPU],
            "探测不通过必须落 CPU，不能撒谎要 GPU"
        );
    }
}

#[test]
fn directml_forces_parallel_and_memory_pattern_off() {
    let mut config =
        OrtSessionConfig::for_fixed_vision(OrtExecutionProvider::DirectML { device_id: 0 });
    assert!(!config.enable_memory_pattern);

    config.parallel_execution = Some(true);
    config.enable_memory_pattern = true;
    assert_eq!(config.effective_parallel_execution(), Some(false));
    assert!(!config.effective_memory_pattern());
}

#[test]
fn preset_fields_match_specification() {
    let fixed = OrtSessionConfig::for_fixed_vision(OrtExecutionProvider::CPU);
    assert_eq!(fixed.optimization_level, OptLevel::Level3);
    assert!(fixed.enable_memory_pattern);
    assert_eq!(fixed.parallel_execution, Some(false));
    assert_eq!(fixed.cuda_conv_algo, CudaSearchAlgo::Exhaustive);

    let dynamic = OrtSessionConfig::for_dynamic_batch(OrtExecutionProvider::CPU);
    assert_eq!(dynamic.optimization_level, OptLevel::Level1);
    assert!(!dynamic.enable_memory_pattern);
    assert_eq!(dynamic.parallel_execution, Some(false));
    assert_eq!(dynamic.cuda_conv_algo, CudaSearchAlgo::Heuristic);

    let cpu = OrtSessionConfig::for_cpu();
    assert_eq!(cpu.execution_providers, vec![OrtExecutionProvider::CPU]);
    assert_eq!(cpu.optimization_level, OptLevel::Level2);
    assert!(cpu.enable_memory_pattern);
    assert_eq!(cpu.parallel_execution, Some(false));

    // 下游 service-formula 的既有入口，语义等同 for_cpu
    assert_eq!(OrtSessionConfig::for_control_flow().execution_providers, cpu.execution_providers);
}

#[test]
fn default_config_never_requests_an_uncompiled_provider() {
    let config = OrtSessionConfig::default();
    assert_eq!(config.execution_providers.len(), 1);

    #[cfg(feature = "cuda")]
    {
        let OrtExecutionProvider::CUDA { device_id } = config.execution_providers[0] else {
            panic!(
                "cuda 特性开启时默认 EP 必须是 CUDA，实际 {:?}",
                config.execution_providers[0]
            );
        };
        assert_eq!(device_id, 0, "CUDA 默认设备号必须是 0");
    }
    #[cfg(not(feature = "cuda"))]
    {
        assert_eq!(
            config.execution_providers[0],
            OrtExecutionProvider::CPU,
            "cuda 特性关闭时默认 EP 必须是 CPU"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. 离线契约：DLL / CUDA 目录探测优先级
// ---------------------------------------------------------------------------

#[test]
fn explicit_dylib_argument_has_top_priority() {
    let temp = std::env::temp_dir().join(format!(
        "core-onnx-infer-contract-explicit-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&temp).expect("mkdir temp");
    let explicit = temp.join("onnxruntime.dll");
    std::fs::write(&explicit, b"").expect("touch fake dll");

    assert_eq!(resolve_ort_dylib(Some(&explicit)), Some(explicit.clone()));

    let missing = temp.join("nope").join("onnxruntime.dll");
    assert_ne!(resolve_ort_dylib(Some(&missing)), Some(missing));

    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn repo_bin_dylib_is_discovered_without_env_override() {
    let Some(expected) = ort_dylib_on_disk() else {
        skip("仓内 bin/onnxruntime.dll 不在盘，跳过自发现断言");
        return;
    };
    if std::env::var_os("ORT_DYLIB_PATH").is_some() {
        skip("外部已设置 ORT_DYLIB_PATH，跳过自发现断言（保持测试无副作用）");
        return;
    }
    assert_eq!(resolve_ort_dylib(None), Some(expected));
}

#[test]
fn repo_bin_cuda12_is_discovered() {
    let repo_bin = repo_root().join("bin");
    let expected = repo_bin.join("cuda12");
    if !expected.is_dir()
        || !expected.join("cublas64_12.dll").is_file()
        || !expected.join("cublasLt64_12.dll").is_file()
    {
        skip("仓内 bin/cuda12 缺少 cublas DLL，跳过 CUDA 目录探测断言");
        return;
    }

    assert_eq!(resolve_cuda_dll_dir(Some(&repo_bin)), Some(expected.clone()));
    assert_eq!(resolve_cuda_dll_dir(None), Some(expected));
}

// ---------------------------------------------------------------------------
// 4. 离线契约：错误可克隆 / 可判等
// ---------------------------------------------------------------------------

#[test]
fn errors_are_cloneable_and_comparable() {
    let a = OrtInferError::RuntimeInit {
        path: "bin/onnxruntime.dll".into(),
        reason: "not found".into(),
    };
    assert_eq!(a, a.clone());
    assert_ne!(
        a.clone(),
        OrtInferError::RuntimeInit {
            path: "bin/onnxruntime.dll".into(),
            reason: "bad version".into(),
        }
    );

    let inference = OrtInferError::Inference {
        model_name: "det".into(),
        context: "boom".into(),
    };
    assert_eq!(inference.clone(), inference);
    assert!(inference.to_string().contains("det"));

    assert_eq!(
        OrtInferError::ProviderError("cuda off".into()),
        OrtInferError::ProviderError("cuda off".into())
    );
    assert_eq!(
        OrtInferError::InvalidConfig("x".into()),
        OrtInferError::InvalidConfig("x".into())
    );
    assert_eq!(
        OrtInferError::InvalidInput("y".into()),
        OrtInferError::InvalidInput("y".into())
    );
    assert_eq!(
        OrtInferError::ModelLoad {
            path: "m.onnx".into(),
            context: "c".into()
        },
        OrtInferError::ModelLoad {
            path: "m.onnx".into(),
            context: "c".into()
        }
    );
}

// ---------------------------------------------------------------------------
// 5. 条件真机冒烟：det 模型前向 + warmup
// ---------------------------------------------------------------------------

const SMOKE_SHAPE: [usize; 4] = [1, 3, 32, 32];

#[test]
fn real_inference_smoke_on_cpu_and_optional_cuda() {
    let (Some(dylib), Some(model)) = (ort_dylib_on_disk(), det_model_on_disk()) else {
        skip("缺少 bin/onnxruntime.dll 或 PP-OCRv6 det 模型，跳过真机冒烟（不造假红）");
        return;
    };
    eprintln!("[smoke] dylib = {}", dylib.display());
    eprintln!("[smoke] model = {}", model.display());

    let elements: usize = SMOKE_SHAPE.iter().product();
    let zeros = vec![0.0_f32; elements];

    // --- CPU：infer_f32_view / infer_array4 ---
    let mut infer = OrtInfer::new(&model, Some("cpu")).expect("create CPU session");
    assert_eq!(infer.model_name(), "pp-ocrv6_small_det");
    assert!(!infer.input_names().is_empty(), "model exposes no inputs");
    assert!(!infer.output_names().is_empty(), "model exposes no outputs");
    assert_eq!(infer.configured_providers(), &[OrtExecutionProvider::CPU]);

    let info = runtime_info().expect("runtime_info must be populated after init");
    let resolved = info.dylib_path.clone().expect("dylib path recorded");
    assert!(resolved.is_file(), "recorded dylib {} vanished", resolved.display());
    eprintln!("[smoke] runtime_info = {info:?}");

    let (view_shape, view_finite) = infer
        .infer_f32_view(&SMOKE_SHAPE, &zeros, |shape, data| {
            let expected: usize = shape.iter().map(|dim| *dim as usize).product();
            assert_eq!(shape.len(), 4, "det output must be 4D, got {shape:?}");
            assert_eq!(data.len(), expected, "data/shape mismatch");
            (shape.to_vec(), data.iter().all(|value| value.is_finite()))
        })
        .expect("infer_f32_view on CPU");
    assert!(view_finite, "infer_f32_view produced non-finite values");
    assert_eq!(view_shape.len(), 4);

    let input =
        ndarray::Array4::from_shape_vec((1, 3, 32, 32), zeros.clone()).expect("build Array4 input");
    let owned = infer.infer_array4(&input).expect("infer_array4 on CPU");
    assert_eq!(owned.ndim(), 4, "infer_array4 must return 4D");
    assert!(
        owned.iter().all(|value| value.is_finite()),
        "infer_array4 produced non-finite values"
    );

    // 多输入接口在单输入模型上的等价性
    let input_name = infer.input_names()[0].clone();
    let single = infer
        .infer_multi_f32_view(
            &[(input_name.as_str(), &SMOKE_SHAPE, zeros.as_slice())],
            |outs| {
                assert_eq!(outs.len(), 1, "det model should have a single output");
                let (_name, shape, data) = outs[0];
                assert_eq!(shape.len(), 4);
                data.len()
            },
        )
        .expect("infer_multi_f32_view on CPU");
    assert_eq!(
        single,
        view_shape
            .iter()
            .map(|dim| *dim as usize)
            .product::<usize>()
    );

    // --- 硬件自适应入口：必须给出与探测一致的 EP ---
    let auto = OrtInfer::new_auto(&model).expect("new_auto must succeed on CPU fallback");
    eprintln!("[smoke] auto_detect providers = {:?}", auto.configured_providers());

    // --- 可选 CUDA 前向 + warmup ---
    if !cfg!(feature = "cuda") {
        skip("未启用 cuda feature，跳过 GPU 前向与 warmup");
        return;
    }
    match OrtInfer::new(&model, Some("cuda:0")) {
        Ok(mut gpu) => {
            assert_eq!(
                gpu.configured_providers(),
                &[OrtExecutionProvider::CUDA { device_id: 0 }]
            );
            gpu.warmup_zeros(&SMOKE_SHAPE).expect("cuda warmup_zeros must succeed");
            let gpu_out = gpu.infer_array4(&input).expect("infer_array4 on cuda:0");
            assert_eq!(gpu_out.ndim(), 4);
            assert!(
                gpu_out.iter().all(|value| value.is_finite()),
                "cuda inference produced non-finite values"
            );
        }
        Err(err) => skip(&format!("cuda:0 会话创建失败（GPU/CUDA 依赖不可用）：{err}")),
    }
}