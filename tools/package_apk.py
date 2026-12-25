#!/usr/bin/env python3
"""Build separate 32-bit and 64-bit RustGL renderer plugin APKs.

Inputs (all produced by .github/workflows/android.yml):

    artifacts/rustgl/<abi>/librust_gl.so   cross-built with cargo-ndk, one per ABI

Outputs (written to --output, default artifacts/release):

    rustgl-32bit-<version>.apk       armeabi-v7a + x86
    rustgl-64bit-<version>.apk       arm64-v8a + x86_64
    rustgl-gurkha-<abi>.zip          the bare library + build metadata, per ABI
    rustgl-local-import.zip          Zalith/Gurkha "local renderer plugin" import
    SHA256SUMS, build-info.json

Each APK is assembled without Gradle: aapt2 links the manifest and string
resources, javac + d8 build classes.dex from the information Activity, only the
matching-width native libraries are added, and zipalign + apksigner finish it.
Every tool comes from the Android SDK passed with --sdk (or $ANDROID_HOME).

Signing: set APK_KEYSTORE_BASE64 (+ APK_KEYSTORE_PASSWORD, APK_KEY_ALIAS) to
sign with a persistent key. Without them an ephemeral key is generated for this
build only; installing a later build signed differently then requires
uninstalling the plugin first. The plugin holds no data of its own, so that
only drops the renderer selection, never a launcher or Minecraft data.
"""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "android-plugin"
PLUGIN_RES = PLUGIN / "res"
MANIFEST = PLUGIN / "AndroidManifest.xml"
CONFIG = PLUGIN / "renderer-config.json"
JAVA_SOURCE = PLUGIN / "java"
DOCS = ROOT / "docs"
TOOLS = ROOT / "tools"

ABIS = {
    "arm64-v8a": (2, 183),   # ELFCLASS64, EM_AARCH64
    "armeabi-v7a": (1, 40),  # ELFCLASS32, EM_ARM
    "x86": (1, 3),           # ELFCLASS32, EM_386
    "x86_64": (2, 62),       # ELFCLASS64, EM_X86_64
}
ABI_GROUPS = {
    "32bit": ("armeabi-v7a", "x86"),
    "64bit": ("arm64-v8a", "x86_64"),
}

TITLES = {
    "rustgl_spoof_title": "Report OpenGL 4.5 core to the game (needed by most mods)",
    "rustgl_debug_title": "RustGL draw diagnostics (slow)",
    "rustgl_trace_title": "Trace every GL call (very slow, log only)",
    "rustgl_framestats_title": "Log frame-time percentiles (p50/p95/p99, log only)",
}

# What cargo produces, and what ships. They differ on purpose: launchers ask for the
# library under the name they derive from the plugin's display name - "RustGL" becomes
# librustgl.so - and they load that name, not the one the crate happens to be called. A
# library shipped as librust_gl.so is a library those launchers never find.
LIBRARY_BUILD_NAME = "librust_gl.so"
LIBRARY_NAME = "librustgl.so"

PACKAGE_NAME = "np.com.gurkha.rustgl.plugin"
APP_LABEL = "RustGL (Gurkha build)"
BUILD_METADATA_NAME = "build-info.json"


def run(*command, **kwargs):
    printable = " ".join(str(part) for part in command)
    print(f"+ {printable}")
    subprocess.run([str(part) for part in command], check=True, **kwargs)


def tool(sdk: Path, name: str) -> Path:
    """Find a build-tools binary; prefer the newest installed build-tools."""
    root = sdk / "build-tools"
    if not root.is_dir():
        raise SystemExit(f"No Android build-tools under {root}")
    versions = sorted((p for p in root.iterdir() if p.is_dir()), key=version_key, reverse=True)
    for version in versions:
        candidate = version / name
        if candidate.exists():
            return candidate
    raise SystemExit(f"{name} not found in any build-tools under {root}")


def version_key(path: Path):
    parts = []
    for chunk in path.name.split("."):
        parts.append((0, int(chunk)) if chunk.isdigit() else (1, chunk))
    return parts


def android_jar(sdk: Path, minimum: int = 34) -> Path:
    platforms = sorted(
        (p for p in (sdk / "platforms").iterdir()
         if p.is_dir() and (p / "android.jar").exists()),
        key=version_key,
        reverse=True,
    )
    for platform in platforms:
        number = "".join(ch for ch in platform.name if ch.isdigit())
        if number and int(number) >= minimum:
            return platform / "android.jar"
    raise SystemExit(f"No android.jar for API {minimum}+ under {sdk / 'platforms'}")


def java_home() -> Path:
    """A JDK (not a JRE): javac for the Activity, keytool for the signing key."""
    candidates = []
    if os.environ.get("JAVA_HOME"):
        candidates.append(Path(os.environ["JAVA_HOME"]))
    which = shutil.which("javac")
    if which:
        candidates.append(Path(which).resolve().parent.parent)
    for candidate in candidates:
        if (candidate / "bin" / "javac").exists() and (candidate / "bin" / "keytool").exists():
            return candidate
    raise SystemExit("No JDK with javac and keytool found (set JAVA_HOME)")


def escape_resource_text(text: str) -> str:
    """Escape a string for an Android <string> resource (aapt2 rules)."""
    out = text.replace("\\", "\\\\").replace("&", "&amp;")
    out = out.replace("<", "&lt;").replace(">", "&gt;")
    return out.replace('"', '\\"').replace("'", "\\'")


def write_strings(target: Path, config_json: str, version_name: str) -> None:
    strings = [f'<string name="app_name">{escape_resource_text(APP_LABEL)}</string>',
               f'<string name="config">{escape_resource_text(config_json)}</string>']
    for key, value in TITLES.items():
        strings.append(f'<string name="{key}">{escape_resource_text(value)}</string>')
    strings.append(f'<string name="plugin_version">{escape_resource_text(version_name)}</string>')
    target.mkdir(parents=True, exist_ok=True)
    (target / "values" / "strings.xml").parent.mkdir(parents=True, exist_ok=True)
    (target / "values" / "strings.xml").write_text(
        '<?xml version="1.0" encoding="utf-8"?>\n<resources>\n    '
        + "\n    ".join(strings)
        + "\n</resources>\n",
        encoding="utf-8",
    )


def verify_elf(path: Path, abi: str) -> None:
    header = path.read_bytes()[:20]
    if len(header) < 20 or header[:4] != b"\x7fELF":
        raise SystemExit(f"{path} is not an ELF file")
    elf_class, machine = ABIS[abi]
    if header[4] != elf_class or header[5] != 1:
        raise SystemExit(f"{path} is not a little-endian ELF{elf_class * 32} library")
    actual = int.from_bytes(header[18:20], "little")
    if actual != machine:
        raise SystemExit(f"{path} is ELF machine {actual}, expected {machine} ({abi})")


def collect_libraries(native_dir: Path):
    libraries = {}
    for abi in ABIS:
        library = native_dir / abi / LIBRARY_BUILD_NAME
        if not library.is_file():
            raise SystemExit(f"Missing {library}; build the renderer for every ABI first")
        verify_elf(library, abi)
        data = library.read_bytes()
        libraries[abi] = {
            "path": library,
            "sha256": hashlib.sha256(data).hexdigest(),
            "size": len(data),
        }
    return libraries


def manifest_versions():
    text = MANIFEST.read_text(encoding="utf-8")
    code = text.split('android:versionCode="', 1)[1].split('"', 1)[0]
    name = text.split('android:versionName="', 1)[1].split('"', 1)[0]
    return int(code), name


def java_modified_utf8(text: str) -> bytes:
    """Encode text the way java.io.DataOutputStream.writeUTF does."""
    out = bytearray()
    for char in text:
        code = ord(char)
        if code == 0:
            out += b"\xc0\x80"
        elif code < 0x80:
            out.append(code)
        elif code < 0x800:
            out += bytes([0xC0 | (code >> 6), 0x80 | (code & 0x3F)])
        elif 0xD800 <= code <= 0xDFFF:
            raise SystemExit("Surrogate code points are not supported in plugin text")
        else:
            out += bytes([0xE0 | (code >> 12), 0x80 | ((code >> 6) & 0x3F), 0x80 | (code & 0x3F)])
    return bytes(out)


def write_local_import(target: Path, build_info: dict) -> None:
    """Zalith/Gurkha local renderer plugin: a folder with `config` and libs/<arch>/."""
    renderer = {
        "pluginVersion": 1,
        "rendererId": "opengles3_rust",
        "rendererDisplayName": APP_LABEL,
        "glName": LIBRARY_NAME,
        # A leading "/" makes the launcher prepend libs/<arch> of the imported folder.
        "eglName": f"/{LIBRARY_NAME}",
        "boatEnv": {
            "LIBGL_ES": "3",
            "RENDERER_BACKEND": "gles",
            "RENDERER_SPOOF_GL": "1",
        },
        "pojavEnv": {
            "LIBGL_ES": "3",
            "RENDERER_BACKEND": "gles",
            "RENDERER_SPOOF_GL": "1",
            "JAVA_TOOL_OPTIONS": "-Dorg.lwjgl.util.NoChecks=true",
        },
        "dlopenList": [],
    }
    payload = java_modified_utf8(json.dumps(renderer, separators=(",", ":")))
    with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("config", (len(payload)).to_bytes(2, "big") + payload)
        for abi, info in build_info["libraries"].items():
            archive.write(info["path"], f"libs/{abi}/{LIBRARY_NAME}")
        archive.writestr("README.txt", (DOCS / "ANDROID_APKS.md").read_text(encoding="utf-8"))


def write_abi_zips(output: Path, build_info: dict) -> None:
    for abi, info in build_info["libraries"].items():
        target = output / f"rustgl-gurkha-{abi}.zip"
        metadata = {
            "abi": abi,
            "library": LIBRARY_NAME,
            "sha256": info["sha256"],
            "size": info["size"],
            "version": build_info["versionName"],
            "source": build_info.get("source"),
        }
        with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED) as archive:
            archive.write(info["path"], LIBRARY_NAME)
            archive.writestr("build.json", json.dumps(metadata, indent=2) + "\n")
            archive.writestr("README.txt", (DOCS / "ANDROID_APKS.md").read_text(encoding="utf-8"))
            if (ROOT / "NOTICE").exists():
                archive.write(ROOT / "NOTICE", "NOTICE")


def clear_previous_apks(output: Path) -> None:
    """Prevent an older universal/split APK from leaking into a later release build."""
    for pattern in ("rustgl-universal-*.apk", "rustgl-32bit-*.apk", "rustgl-64bit-*.apk"):
        for apk in output.glob(pattern):
            apk.unlink()
            apk.with_suffix(apk.suffix + ".idsig").unlink(missing_ok=True)


def prepare_assets(
    staging: Path, build_info: dict, config_json: str, abis: tuple[str, ...]
) -> None:
    assets = staging / "assets"
    assets.mkdir(parents=True, exist_ok=True)
    (assets / BUILD_METADATA_NAME).write_text(json.dumps(build_info, indent=2) + "\n")
    (assets / "renderer-config.json").write_text(config_json + "\n")
    (assets / "README.txt").write_text((DOCS / "ANDROID_APKS.md").read_text(encoding="utf-8"))
    if (ROOT / "NOTICE").exists():
        shutil.copy2(ROOT / "NOTICE", assets / "NOTICE")
    for abi in abis:
        (staging / "lib" / abi).mkdir(parents=True, exist_ok=True)
        shutil.copy2(build_info["libraries"][abi]["path"], staging / "lib" / abi / LIBRARY_NAME)


def keystore(tmp: Path):
    encoded = os.environ.get("APK_KEYSTORE_BASE64")
    password = os.environ.get("APK_KEYSTORE_PASSWORD")
    alias = os.environ.get("APK_KEY_ALIAS")
    if encoded:
        store = tmp / "signing.keystore"
        store.write_bytes(base64.b64decode(encoded))
        if not password or not alias:
            raise SystemExit("APK_KEYSTORE_BASE64 needs APK_KEYSTORE_PASSWORD and APK_KEY_ALIAS")
        return store, password, alias, False
    store = tmp / "ephemeral.p12"
    password = secrets.token_urlsafe(32)
    alias = "rustgl-plugin"
    environment = dict(os.environ, APK_SIGNING_PASSWORD=password)
    run(java_home() / "bin" / "keytool", "-genkeypair", "-keystore", store,
        "-storetype", "PKCS12", "-storepass:env", "APK_SIGNING_PASSWORD", "-alias", alias,
        "-keyalg", "RSA", "-keysize", "3072", "-validity", "3650",
        "-dname", "CN=RustGL Renderer Plugin (Gurkha build)", "-noprompt", env=environment)
    return store, password, alias, True


def align(zipalign: Path, source: Path, target: Path) -> None:
    """16 KB page alignment (Android 15+) when this build-tools supports it."""
    try:
        run(zipalign, "-f", "-P", "16", "4", source, target)
    except subprocess.CalledProcessError:
        print("-P is unsupported by this build-tools, falling back to 4-byte alignment")
        run(zipalign, "-f", "4", source, target)


def check_alignment(zipalign: Path, apk: Path) -> None:
    for extra in (["-P", "16"], []):
        try:
            run(zipalign, "-c", *extra, "4", apk)
            return
        except subprocess.CalledProcessError:
            continue
    raise SystemExit(f"zipalign -c failed for {apk}")


def build_apk_variant(
    *,
    group: str,
    abis: tuple[str, ...],
    base_apk: Path,
    produced_dex: Path,
    build_info: dict,
    config_json: str,
    tmp: Path,
    output: Path,
    store: Path,
    password: str,
    alias: str,
    aapt2: Path,
    zipalign: Path,
    apksigner: Path,
) -> Path:
    variant_info = {
        **build_info,
        "abiGroup": group,
        "abis": list(abis),
        "libraries": {abi: build_info["libraries"][abi] for abi in abis},
    }
    staging = tmp / f"staging-{group}"
    prepare_assets(staging, variant_info, config_json, abis)

    unsigned = tmp / f"unsigned-{group}.apk"
    shutil.copy2(base_apk, unsigned)
    # Add the common dex and only this APK's native ABI group and metadata.
    with zipfile.ZipFile(unsigned, "a") as archive:
        archive.write(produced_dex, "classes.dex", zipfile.ZIP_STORED)
        for path in sorted((staging / "lib").rglob("*.so")):
            archive.write(path, path.relative_to(staging), zipfile.ZIP_DEFLATED)
        for path in sorted((staging / "assets").rglob("*")):
            if path.is_file():
                archive.write(path, path.relative_to(staging), zipfile.ZIP_DEFLATED)

    aligned = tmp / f"aligned-{group}.apk"
    align(zipalign, unsigned, aligned)
    environment = dict(os.environ, APK_SIGNING_PASSWORD=password)
    apk = output / f"rustgl-{group}-{build_info['versionName']}.apk"
    run(apksigner, "sign", "--ks", store, "--ks-key-alias", alias,
        "--ks-pass", "env:APK_SIGNING_PASSWORD", "--key-pass", "env:APK_SIGNING_PASSWORD",
        "--out", apk, aligned, env=environment)
    run(apksigner, "verify", "--verbose", "--print-certs", apk)
    check_alignment(zipalign, apk)
    idsig = apk.with_suffix(apk.suffix + ".idsig")
    if idsig.exists():
        idsig.unlink()
    run(aapt2, "dump", "badging", apk)
    print(f"Built {apk} for {', '.join(abis)}")
    return apk


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--native", type=Path, default=ROOT / "artifacts" / "rustgl",
                        help=f"directory with <abi>/{LIBRARY_BUILD_NAME}")
    parser.add_argument("--sdk", type=Path, default=os.environ.get("ANDROID_HOME"),
                        help="Android SDK root (default: $ANDROID_HOME)")
    parser.add_argument("--output", type=Path, default=ROOT / "artifacts" / "release")
    parser.add_argument("--metadata", type=Path,
                        help="optional JSON with native build metadata to embed")
    args = parser.parse_args()
    if not args.sdk:
        parser.error("Android SDK required (--sdk or $ANDROID_HOME)")

    version_code, version_name = manifest_versions()
    config_json = json.dumps(json.loads(CONFIG.read_text(encoding="utf-8")),
                             separators=(",", ":"), ensure_ascii=False)
    libraries = collect_libraries(args.native)

    source = None
    provenance = ROOT / "renderer-source.json"
    if provenance.exists():
        source = json.loads(provenance.read_text(encoding="utf-8"))
    metadata = json.loads(args.metadata.read_text(encoding="utf-8")) if args.metadata else {}
    build_info = {
        "package": PACKAGE_NAME,
        "versionCode": version_code,
        "versionName": version_name,
        "renderedFrom": "android-plugin/AndroidManifest.xml",
        "abiGroups": {group: list(abis) for group, abis in ABI_GROUPS.items()},
        "libraries": {abi: {"sha256": info["sha256"], "size": info["size"], "path": str(info["path"])}
                      for abi, info in libraries.items()},
        "source": source,
        "build": metadata,
    }

    args.output.mkdir(parents=True, exist_ok=True)
    clear_previous_apks(args.output)
    jar = android_jar(args.sdk)
    aapt2 = tool(args.sdk, "aapt2")
    zipalign = tool(args.sdk, "zipalign")
    apksigner = tool(args.sdk, "apksigner")
    d8 = tool(args.sdk, "lib/d8.jar")
    javac = java_home() / "bin" / "javac"
    java = java_home() / "bin" / "java"

    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        res = tmp / "res"
        # Committed resources (launcher icon, adaptive icon XML, colours) first,
        # then the generated strings: the v2 renderer config is a string resource.
        if PLUGIN_RES.is_dir():
            shutil.copytree(PLUGIN_RES, res)
        write_strings(res, config_json, version_name)
        compiled = tmp / "compiled-resources.zip"
        run(aapt2, "compile", "--dir", res, "-o", compiled)

        base_apk = tmp / "manifest-resources.apk"
        run(aapt2, "link", "-I", jar, "--manifest", MANIFEST, "-o", base_apk,
            "--min-sdk-version", "26", "--target-sdk-version", "34",
            "--auto-add-overlay", compiled)

        classes = tmp / "classes"
        classes.mkdir()
        run(javac, "-source", "11", "-target", "11", "-nowarn", "-classpath", jar,
            "-d", classes, JAVA_SOURCE / "np" / "com" / "gurkha" / "rustgl" / "plugin" / "MainActivity.java")
        dex = tmp / "dex"
        dex.mkdir()
        run(java, "-cp", d8, "com.android.tools.r8.D8", "--min-api", "26", "--lib", jar,
            "--output", dex, *sorted(classes.rglob("*.class")))
        produced_dex = dex / "classes.dex"
        if not produced_dex.is_file():
            raise SystemExit("d8 did not produce classes.dex")

        store, password, alias, ephemeral = keystore(tmp)
        build_info["signedWithPersistentKey"] = not ephemeral
        built_apks = []
        for group, abis in ABI_GROUPS.items():
            built_apks.append(build_apk_variant(
                group=group,
                abis=abis,
                base_apk=base_apk,
                produced_dex=produced_dex,
                build_info=build_info,
                config_json=config_json,
                tmp=tmp,
                output=args.output,
                store=store,
                password=password,
                alias=alias,
                aapt2=aapt2,
                zipalign=zipalign,
                apksigner=apksigner,
            ))
        if ephemeral:
            print("::warning title=Ephemeral signing key::These APKs were signed with a "
                  "key generated for this build only; a later build needs the plugin "
                  "uninstalled before it can be installed over this one.")

    write_abi_zips(args.output, build_info)
    write_local_import(args.output / "rustgl-local-import.zip", build_info)

    files = sorted(p for p in args.output.iterdir() if p.is_file() and p.name != "SHA256SUMS")
    (args.output / "SHA256SUMS").write_text("".join(
        f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in files))
    (args.output / BUILD_METADATA_NAME).write_text(json.dumps(build_info, indent=2) + "\n")
    print("Built " + ", ".join(str(apk) for apk in built_apks))
    return 0


if __name__ == "__main__":
    sys.exit(main())
