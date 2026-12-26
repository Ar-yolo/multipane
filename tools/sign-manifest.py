#!/usr/bin/env python3
"""给更新清单 latest.json 加上 Ed25519 签名（signature 字段）。

用法：
    python tools/sign-manifest.py [latest.json 路径] --key <私钥.pem>
也可以用环境变量 MULTIPANE_UPDATE_KEY 指定私钥路径，默认清单路径为仓库根的 latest.json。

私钥不随仓库分发（离线保存在发布者本机）；需要 PATH 里有支持 Ed25519 的 openssl 3.x。
签名负载由本脚本与客户端 src/update.rs 的 manifest_payload 共同约定：
    multipane-update-v1\\n{version}\\n{SHA256 大写}\\n{download_global}\\n{notes}\\n
客户端会校验除 signature 外的全部安全相关字段，任何改动都会导致验签失败。
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile

DOMAIN = "multipane-update-v1"


def manifest_payload(manifest: dict) -> bytes:
    version = str(manifest.get("version", "")).strip().lstrip("vV")
    sha256 = str(manifest.get("sha256", "")).strip().upper()
    download_url = str(manifest.get("download_global", "")).strip()
    notes = manifest.get("notes")
    if not isinstance(notes, str):
        notes = ""
    return (
        f"{DOMAIN}\n{version}\n{sha256}\n{download_url}\n{notes}\n"
    ).encode("utf-8")


def find_openssl() -> str:
    exe = os.environ.get("OPENSSL") or shutil.which("openssl")
    if not exe:
        sys.exit("找不到 openssl：请安装 OpenSSL 3.x 或设置环境变量 OPENSSL")
    return exe


def sign(payload: bytes, key_path: str) -> bytes:
    exe = find_openssl()
    with tempfile.TemporaryDirectory(prefix="multipane-sign-") as td:
        src = os.path.join(td, "payload.bin")
        sig = os.path.join(td, "sig.bin")
        with open(src, "wb") as f:
            f.write(payload)
        subprocess.run(
            [exe, "pkeyutl", "-sign", "-rawin", "-inkey", key_path, "-in", src, "-out", sig],
            check=True,
        )
        with open(sig, "rb") as f:
            raw = f.read()
    if len(raw) != 64:
        sys.exit(f"签名长度异常：{len(raw)}（应为 64 字节）")
    return raw


def main() -> None:
    parser = argparse.ArgumentParser(description="为 Multipane 更新清单签名")
    parser.add_argument("manifest", nargs="?", default=None, help="latest.json 路径")
    parser.add_argument("--key", default=os.environ.get("MULTIPANE_UPDATE_KEY"), help="Ed25519 私钥 PEM")
    args = parser.parse_args()

    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    manifest_path = args.manifest or os.path.join(root, "latest.json")
    if not args.key:
        sys.exit("缺少私钥：传 --key <pem> 或设置环境变量 MULTIPANE_UPDATE_KEY")
    if not os.path.isfile(args.key):
        sys.exit(f"私钥文件不存在：{args.key}")

    with open(manifest_path, "r", encoding="utf-8") as f:
        manifest = json.load(f)
    payload = manifest_payload(manifest)
    raw = sign(payload, args.key)
    manifest["signature"] = raw.hex()

    ordered = {}
    for key in ("version", "notes", "sha256", "download_global", "page_global", "signature"):
        if key in manifest:
            ordered[key] = manifest[key]
    for key, value in manifest.items():
        if key not in ordered:
            ordered[key] = value

    with open(manifest_path, "w", encoding="utf-8", newline="\n") as f:
        json.dump(ordered, f, ensure_ascii=False, indent=2)
        f.write("\n")
    print(f"signed {manifest_path}: {manifest['version']} signature={ordered['signature'][:16]}…")


if __name__ == "__main__":
    main()
