// 🛡️ 自适应 Windows Manifest 合并：拦截 Tauri 默认注入清单机制，阻断 mt.exe LNK1327 链接错误
use std::fs;
use std::path::Path;
use tauri_build::WindowsAttributes;

fn main() {
    let mut attributes = tauri_build::Attributes::new();
    #[cfg(target_os = "windows")]
    {
        attributes = attributes.windows_attributes(WindowsAttributes::new_without_app_manifest());
        embed_manifest_for_all();
    }
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}

/// 手写 Common-Controls v6 清单并以 /MANIFEST:EMBED 注入最终二进制。
#[cfg(target_os = "windows")]
fn embed_manifest_for_all() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR 未由 cargo 提供");
    let manifest_path = Path::new(&out_dir).join("windows-app-manifest.xml");
    fs::write(&manifest_path, r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#).expect("failed to write manifest file");

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest_path.to_str().expect("manifest 路径必须为合法 UTF-8"));
    }
}