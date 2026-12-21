"""紫电 AI 桌面客户端发布中台（跨机可复现，零开发机绝对路径）。

用法：
    python publish_update.py                 # 严格发布：自增版本 + 签名打包 + 上传 R2 + CDN 探针
    python publish_update.py --skip-upload   # 只本地打包，不碰远端（版本仍自增）
    python publish_update.py --no-bump --skip-upload   # 本地复现打包，版本号不动

所有路径由本文件位置推导；所有凭据/远端参数由环境变量给出：
    TAURI_SIGNING_PRIVATE_KEY 或 TAURI_ZIDIAN_AI_SIGNING_KEY（fnox exec --only 注入）
    TAURI_KEY_PASSWORD
    AI_FORGE_R2_REMOTE（默认 r2:ai-toolkit-assets）
    AI_FORGE_ASSETS_BASE（默认 https://assets.geantendormi.top）
    AI_FORGE_PUBKEY_PATH（可选，指向仓库外的离线 .pub 备份）
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent
TAURI_CONF_PATH = ROOT_DIR / "src-tauri" / "tauri.conf.json"
PACKAGE_JSON_PATH = ROOT_DIR / "package.json"
PREPARE_BINS_SCRIPT = ROOT_DIR / "scripts" / "prepare_bins.ps1"
DIST_DIR = ROOT_DIR / "dist"
NSIS_DIR = ROOT_DIR / "src-tauri" / "target" / "release" / "bundle" / "nsis"
RELEASE_TARGET = ROOT_DIR / "src-tauri" / "target" / "release"
LATEST_JSON_PATH = ROOT_DIR / "latest.json"


def fail(message: str) -> None:
    """显式阻断：绝不静默兜底或伪造签名。"""
    print(f"🚨 [严重错误] {message}")
    sys.exit(1)


def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    print(f"  $ {' '.join(cmd)}")
    return subprocess.run(cmd, **kwargs)


def get_file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def resolve_signing_key() -> tuple[Path | None, str, str]:
    """定位签名私钥，返回 (明文文件路径或 None, 私钥文本, 来源描述)。

    来源优先级：TAURI_SIGNING_PRIVATE_KEY > TAURI_ZIDIAN_AI_SIGNING_KEY > 明文 .key 文件。
    第二优先让 `fnox exec --only TAURI_ZIDIAN_AI_SIGNING_KEY` 直接注入私钥，
    因此不再强依赖硬盘上的明文 .key 文件（它可能已被销毁）。
    """
    explicit = os.environ.get("TAURI_SIGNING_PRIVATE_KEY", "").strip()
    if explicit:
        return None, explicit, "env:TAURI_SIGNING_PRIVATE_KEY"

    from_fnox = os.environ.get("TAURI_ZIDIAN_AI_SIGNING_KEY", "").strip()
    if from_fnox:
        return None, from_fnox, "env:TAURI_ZIDIAN_AI_SIGNING_KEY (fnox)"

    key_dir = Path(os.environ.get("USERPROFILE", os.path.expanduser("~"))) / ".tauri"
    key_path = key_dir / "zidian-ai.key"
    if not key_path.is_file():
        return None, "", "missing"
    return key_path, key_path.read_text(encoding="utf-8").strip(), f"file:{key_path}"


def normalize_pubkey(raw: str) -> str:
    """把 .pub 文本规范化为 tauri.conf.json 存放的 base64 形态，便于逐字符比对。"""
    raw = raw.strip()
    if raw.startswith("ZFc1"):
        raw = base64.b64decode(raw).decode("utf-8").strip()
    if not raw.startswith("dW50"):
        raw = base64.b64encode(raw.encode("utf-8")).decode("utf-8")
    return raw


def pubkey_candidates() -> list[Path]:
    """候选 .pub 位置：显式指定 > ~/.tauri > 仓库 public/。

    仓库外的离线备份用 AI_FORGE_PUBKEY_PATH 指进来，以保持本脚本零开发机绝对路径。
    """
    override = os.environ.get("AI_FORGE_PUBKEY_PATH", "").strip()
    home_dir = Path(os.environ.get("USERPROFILE", os.path.expanduser("~")))
    candidates = []
    if override:
        candidates.append(Path(override))
    candidates.append(home_dir / ".tauri" / "zidian-ai.key.pub")
    candidates.append(ROOT_DIR / "public" / "zidian-ai.key.pub")
    return candidates


def extract_pubkey_id(pubkey_b64: str) -> str:
    """从 base64 公钥里抽出 minisign key id，错配时比看 base64 前缀更好定位。"""
    try:
        decoded = base64.b64decode(normalize_pubkey(pubkey_b64)).decode("utf-8")
    except Exception:
        return ""
    match = re.search(r"minisign public key: ([0-9A-Fa-f]+)", decoded)
    return match.group(1) if match else ""


def assert_pubkey_gate() -> str:
    """公钥一致防呆门禁：所有存在的 .pub 必须与 tauri.conf.json 的 pubkey 100% 相等。

    本次错配事故会让构建产出客户端无法验签的更新包，所以宁可中止也不放行。
    """
    conf_data = json.loads(TAURI_CONF_PATH.read_text(encoding="utf-8"))
    updater = (conf_data.get("plugins") or {}).get("updater") or {}
    configured_pubkey = str(updater.get("pubkey", "")).strip()
    if not configured_pubkey:
        fail("tauri.conf.json 缺少 plugins.updater.pubkey，客户端无法验签，中止")

    checked = 0
    for path in pubkey_candidates():
        if not path.is_file():
            continue
        raw = path.read_text(encoding="utf-8").strip()
        if not raw:
            continue
        normalized = normalize_pubkey(raw)
        try:
            decoded = base64.b64decode(normalized).decode("utf-8")
        except Exception as err:
            fail(f"{path} 不是合法 base64 公钥: {err}")
        if "minisign public key:" not in decoded:
            fail(f"{path} 解码后缺少 'minisign public key:' 标记，不是合法 minisign 公钥")
        if normalized != configured_pubkey:
            fail(
                f"公钥错配！{path} 与 tauri.conf.json plugins.updater.pubkey 不一致，"
                "继续构建会产出客户端无法验签的更新包，中止。\n"
                f"    .pub       key id: {extract_pubkey_id(raw) or '<解析失败>'}\n"
                f"    tauri.conf key id: {extract_pubkey_id(configured_pubkey) or '<解析失败>'}"
            )
        checked += 1
        print(f"  ✅ 公钥门禁通过: {path} == tauri.conf.json ({configured_pubkey[:24]}...)")

    if checked == 0:
        fail("未找到任何 zidian-ai.key.pub（AI_FORGE_PUBKEY_PATH / ~/.tauri / public/），无法校验公钥一致性，中止")
    return configured_pubkey


def bump_version() -> tuple[str, str]:
    conf_data = json.loads(TAURI_CONF_PATH.read_text(encoding="utf-8"))
    old_version = str(conf_data.get("version", "0.0.0"))
    parts = old_version.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        fail(f"tauri.conf.json 版本号不是 SemVer 三段式: {old_version}")
    parts[2] = str(int(parts[2]) + 1)
    new_version = ".".join(parts)

    conf_data["version"] = new_version
    TAURI_CONF_PATH.write_text(json.dumps(conf_data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    if PACKAGE_JSON_PATH.is_file():
        pkg_data = json.loads(PACKAGE_JSON_PATH.read_text(encoding="utf-8"))
        pkg_data["version"] = new_version
        PACKAGE_JSON_PATH.write_text(json.dumps(pkg_data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    return old_version, new_version


def prepare_bins(skip_worker_build: bool = False) -> None:
    if not PREPARE_BINS_SCRIPT.is_file():
        fail(f"缺少运行时准备脚本: {PREPARE_BINS_SCRIPT}")
    pwsh = shutil.which("pwsh") or shutil.which("powershell")
    if not pwsh:
        fail("未找到 pwsh/powershell，无法执行 scripts/prepare_bins.ps1")
    cmd = [pwsh, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(PREPARE_BINS_SCRIPT)]
    if skip_worker_build:
        cmd.append("-SkipWorkerBuild")
    res = subprocess.run(cmd)
    if res.returncode != 0:
        fail(f"prepare_bins.ps1 失败 (exit={res.returncode})，基础运行时二进制不齐")


def resolve_rclone() -> list[str]:
    """优先本机 rclone，缺失时回退 `wsl rclone`（本机没有 WSL 发行版则如实报错）。"""
    native = shutil.which("rclone")
    if native:
        return [native]
    if shutil.which("wsl.exe") or shutil.which("wsl"):
        return ["wsl", "rclone"]
    fail("未找到 rclone（本机与 WSL 均无），无法上传；可用 --skip-upload 仅本地打包")
    return []


def to_wsl_path(path: Path) -> str:
    resolved = str(path.resolve())
    return f"/mnt/{resolved[0].lower()}{resolved[2:].replace(chr(92), '/')}"


def main() -> int:
    parser = argparse.ArgumentParser(description="紫电 AI 发布中台")
    parser.add_argument("--skip-upload", action="store_true", help="只本地打包，不上传 R2、不做 CDN 探针")
    parser.add_argument("--no-bump", action="store_true", help="不自动自增版本号")
    parser.add_argument("--skip-worker-build", action="store_true", help="prepare_bins 阶段跳过 ai-forge-translate-worker 编译")
    args = parser.parse_args()

    assets_base = os.environ.get("AI_FORGE_ASSETS_BASE", "https://assets.geantendormi.top").rstrip("/")
    r2_remote = os.environ.get("AI_FORGE_R2_REMOTE", "r2:ai-toolkit-assets")

    print("=" * 70)
    print("🚀 [紫电 AI] 发布中台（可复现精简运行时 + NSIS 安装包）")
    print(f"   仓库根: {ROOT_DIR}")
    print(f"   模式: skip-upload={args.skip_upload} no-bump={args.no_bump}")
    print("=" * 70)

    print("\n🧹 [工序 1/7] 释放后台残留进程锁并清理构建缓存...")
    subprocess.run(["taskkill", "/F", "/IM", "ai-forge.exe"], capture_output=True)
    if RELEASE_TARGET.exists():
        for stray_dll in RELEASE_TARGET.glob("*.dll"):
            try:
                stray_dll.unlink()
            except OSError as err:
                print(f"  [warn] 无法清理 {stray_dll}: {err}")
        print("  ✅ 已清理 target/release 散落 DLL（阻断双重打包）")

    print("\n📦 [工序 2/7] 收敛运行时二进制（幂等，含翻译 Worker 编译）...")
    prepare_bins(skip_worker_build=args.skip_worker_build)

    print("\n🔑 [工序 3/7] 解析签名私钥与版本号...")
    key_path, private_key, key_source = resolve_signing_key()
    if not private_key:
        print("  ⚠️  未找到签名私钥（环境变量与 ~/.tauri/zidian-ai.key 均空）：更新器签名将缺失，不伪造签名")
    else:
        # 只报来源，绝不打印私钥文本或任何片段
        print(f"  ✅ 签名私钥就绪（来源: {key_source}）")

    version_tag = None
    if args.no_bump:
        conf_version = json.loads(TAURI_CONF_PATH.read_text(encoding="utf-8")).get("version", "0.0.0")
        print(f"  ⏭️  跳过版本自增，沿用 v{conf_version}")
        version_tag = f"v{conf_version}"
    else:
        old_version, new_version = bump_version()
        version_tag = f"v{new_version}"
        print(f"  ✅ 语义化版本自增: v{old_version} ➔ {version_tag}")

    assert_pubkey_gate()

    print("\n🎨 [工序 4/7] 前端生产编译...")
    if DIST_DIR.exists():
        shutil.rmtree(DIST_DIR, ignore_errors=True)
    if NSIS_DIR.exists():
        shutil.rmtree(NSIS_DIR, ignore_errors=True)
    if run(["pnpm", "build"], cwd=str(ROOT_DIR), shell=(os.name == "nt")).returncode != 0:
        fail("前端编译失败，中止发布")
    print("  ✅ 前端资产已落盘 dist/")

    print(f"\n🔨 [工序 5/7] Tauri 生产打包 ({version_tag})...")
    env = os.environ.copy()
    env["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"] = os.environ.get("TAURI_KEY_PASSWORD", "")
    if private_key:
        env["TAURI_SIGNING_PRIVATE_KEY"] = private_key
    if key_path is not None:
        env["TAURI_SIGNING_PRIVATE_KEY_PATH"] = str(key_path)
    else:
        # 私钥来自环境变量时绝不能留下 _PATH 指向明文 .key（文件可能已删除，Tauri 会因此报错）
        env.pop("TAURI_SIGNING_PRIVATE_KEY_PATH", None)
    build_res = run(
        ["pnpm", "tauri", "build"],
        cwd=str(ROOT_DIR),
        env=env,
        shell=(os.name == "nt"),
        capture_output=True,
        text=True,
        errors="replace",
    )
    if build_res.stdout:
        print(build_res.stdout)
    if build_res.stderr:
        print(build_res.stderr)
    if build_res.returncode != 0:
        fail("Tauri 打包失败，中止发布（若为更新器签名失败，请检查签名私钥来源）")
    if "does not match the public key" in f"{build_res.stdout or ''}{build_res.stderr or ''}":
        fail("Tauri 构建输出命中公钥错配告警 'does not match the public key'："
             "该更新包客户端无法验签，显式判失败，绝不上传 R2")

    print("\n🔏 [工序 6/7] 提取安装包并生成更新清单...")
    exe_files = sorted(NSIS_DIR.glob("*.exe"), key=lambda f: f.stat().st_mtime, reverse=True)
    if not exe_files:
        fail(f"未生成 NSIS 安装包: {NSIS_DIR}")
    exe_file = exe_files[0]
    sig_files = sorted(NSIS_DIR.glob("*.sig"), key=lambda f: f.stat().st_mtime, reverse=True)
    signature_content = sig_files[0].read_text(encoding="utf-8").strip() if sig_files else ""
    if not signature_content:
        print("  ⚠️  无 .sig 产物：更新清单将不含 signature，客户端无法通过验签热更新")

    local_sha256 = get_file_sha256(exe_file)
    print(f"  • 安装包: {exe_file.name} ({exe_file.stat().st_size / 1024 / 1024:.2f} MB)")
    print(f"  • SHA256: {local_sha256}")

    if args.no_bump:
        versioned_name = "zidian-ai-setup.exe"
        download_url = f"{assets_base}/downloads/{versioned_name}"
    else:
        versioned_name = f"zidian-ai-setup-{version_tag}.exe"
        download_url = f"{assets_base}/downloads/{versioned_name}"

    latest_json_data: dict = {
        "version": version_tag.lstrip("v"),
        "notes": "紫电 AI 精简运行时安装包：pdfium + onnxruntime(CPU) + ffmpeg shared 随包内建",
        "pub_date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {"windows-x86_64": {"url": download_url}},
    }
    if signature_content:
        latest_json_data["platforms"]["windows-x86_64"]["signature"] = signature_content
    LATEST_JSON_PATH.write_text(json.dumps(latest_json_data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"  📄 更新清单已就绪: {LATEST_JSON_PATH}")
    print(f"  🔗 下载链接: {download_url}")

    if args.skip_upload:
        print("\n⏭️  [工序 7/7] --skip-upload：跳过 R2 上传与 CDN 探针，本地打包完成")
        return 0

    print("\n🌐 [工序 7/7] 同步安装包与更新清单到对象存储...")
    rclone = resolve_rclone()
    uses_wsl = rclone[0] == "wsl"
    remote_exe = rclone[1] if uses_wsl else rclone[0]
    exe_arg = to_wsl_path(exe_file) if uses_wsl else str(exe_file)
    json_arg = to_wsl_path(LATEST_JSON_PATH) if uses_wsl else str(LATEST_JSON_PATH)

    uploads = [
        (exe_arg, f"{r2_remote}/downloads/{versioned_name}"),
        (exe_arg, f"{r2_remote}/downloads/zidian-ai-setup.exe"),
        (json_arg, f"{r2_remote}/updates/latest.json"),
    ]
    for src, dst in uploads:
        if run([*rclone, "copyto", src, dst, "-P"]).returncode != 0:
            fail(f"上传失败: {src} -> {dst}")

    def probe(url: str, expected_sha256: str | None = None) -> bool:
        req = urllib.request.Request(url, headers={"User-Agent": "ZiDianAI-Updater/1.0"})
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                data = resp.read()
            print(f"  ✅ 200 OK | {len(data)} 字节 | {url}")
            if expected_sha256:
                actual = hashlib.sha256(data).hexdigest()
                if actual != expected_sha256:
                    print(f"  🚨 哈希不一致 | 期望 {expected_sha256} | 实际 {actual}")
                    return False
                print("     🏆 云端哈希与本地安装包完全一致")
            return True
        except Exception as err:  # 探针失败只影响云端校验结论，如实上报
            print(f"  🚨 探针失败: {err} | {url}")
            return False

    ok = probe(f"{assets_base}/updates/latest.json") and probe(download_url, local_sha256)
    if ok:
        print(f"\n🎉 {version_tag} 已上线，安装包体积收敛，运行时随包内建")
        return 0
    print("\n⚠️ 云端探针异常，请检查对象存储绑定或 CDN 配置")
    return 1


if __name__ == "__main__":
    sys.exit(main())