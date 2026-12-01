"""Tests for drcom.updater: semver, HTTPS/mirror, SHA-256 verification, Zip Slip, apply."""

from __future__ import annotations

import hashlib
import io
import json
import ssl
import tarfile
import urllib.error
import zipfile
from pathlib import Path
from types import SimpleNamespace

import pytest

from drcom import updater


class _FakeResponse:
    def __init__(self, data: bytes, headers: dict | None = None) -> None:
        self._buf = io.BytesIO(data)
        self.headers = headers or {"Content-Length": str(len(data))}

    def read(self, n: int = -1) -> bytes:
        return self._buf.read(n)

    def __enter__(self):
        return self

    def __exit__(self, *_a):
        return False


def test_version_comparison_and_prerelease() -> None:
    assert updater.is_newer("2.2.0", "2.1.1")
    assert updater.is_newer("v2.10.0", "2.2.0")
    assert updater.is_newer("2.2.0", "2.2.0-rc1")
    assert updater.is_newer("2.2.0-rc2", "2.2.0-rc1")
    assert not updater.is_newer("2.2.0", "v2.2.0")
    assert not updater.is_newer("2.1.1", "2.2.0")


def test_mirror_requires_https() -> None:
    url = "https://github.com/hZsFN/jlu-drcom-ng/releases/download/v2.2.0/app.zip"
    assert updater.apply_mirror(url, "") == url
    assert updater.apply_mirror(url, "https://mirror.example.com/") == (
        "https://mirror.example.com/" + url
    )
    with pytest.raises(ValueError):
        updater.apply_mirror(url, "http://insecure.example.com")
    with pytest.raises(ValueError):
        updater.apply_mirror("http://github.com/evil", "")


def test_check_latest_release_merges_sha256sums_and_digest(monkeypatch) -> None:
    zip_hash = "a" * 64
    exe_hash = "b" * 64
    linux_hash = "c" * 64
    release_json = json.dumps(
        {
            "tag_name": "v2.3.0",
            "name": "v2.3.0",
            "body": "Release notes",
            "published_at": "2026-11-22T00:00:00Z",
            "html_url": "https://github.com/hZsFN/jlu-drcom-ng/releases/tag/v2.3.0",
            "assets": [
                {
                    "name": "JLU-DrCOM-NG-2.3.0-setup.exe",
                    "browser_download_url": "https://github.com/example/setup.exe",
                    "size": 1000,
                    "digest": f"sha256:{exe_hash}",
                },
                {
                    "name": "JLU-DrCOM-NG-2.3.0-windows-x64.zip",
                    "browser_download_url": "https://github.com/example/app.zip",
                    "size": 2000,
                },
                {
                    "name": "JLU-DrCOM-NG-2.3.0-linux-x86_64.tar.gz",
                    "browser_download_url": "https://github.com/example/app-linux.tar.gz",
                    "size": 3000,
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/example/SHA256SUMS.txt",
                    "size": 140,
                },
            ],
        }
    ).encode("utf-8")
    sums = (
        f"{zip_hash}  JLU-DrCOM-NG-2.3.0-windows-x64.zip\n"
        f"{linux_hash}  JLU-DrCOM-NG-2.3.0-linux-x86_64.tar.gz\n"
    ).encode("utf-8")

    def fake_urlopen(req, timeout=12.0):
        u = req.full_url
        if u.endswith("SHA256SUMS.txt"):
            return _FakeResponse(sums)
        return _FakeResponse(release_json)

    monkeypatch.setattr(updater, "build_ssl_context", lambda: None)
    monkeypatch.setattr(updater.urllib.request, "urlopen", fake_urlopen)
    has_upd, info = updater.check_latest_release(current_version="2.2.0")
    assert has_upd
    assert info.version == "2.3.0"

    inst = updater.select_asset(info, install_kind="windows_installer")
    port = updater.select_asset(info, install_kind="windows_portable")
    linux = updater.select_asset(info, install_kind="linux_bundle", machine="x86_64")
    assert inst is not None and inst.sha256 == exe_hash
    assert port is not None and port.sha256 == zip_hash
    assert linux is not None and linux.sha256 == linux_hash


def test_download_and_verify_enforces_sha256(tmp_path, monkeypatch) -> None:
    payload = b"hello-drcom-release-bytes"
    good_hash = hashlib.sha256(payload).hexdigest()
    bad_hash = "0" * 64

    asset_no_hash = updater.ReleaseAsset(
        name="app.zip", url="https://example.com/app.zip", size=len(payload), sha256=""
    )
    with pytest.raises(ValueError):
        updater.download_and_verify(asset_no_hash, tmp_path)

    monkeypatch.setattr(
        updater.urllib.request, "urlopen", lambda req, timeout=120: _FakeResponse(payload)
    )
    asset_bad = updater.ReleaseAsset(
        name="app.zip", url="https://example.com/app.zip", size=len(payload), sha256=bad_hash
    )
    with pytest.raises(ValueError):
        updater.download_and_verify(asset_bad, tmp_path)
    assert not (tmp_path / "app.zip").exists()
    assert not (tmp_path / "app.zip.part").exists()

    asset_good = updater.ReleaseAsset(
        name="app.zip", url="https://example.com/app.zip", size=len(payload), sha256=good_hash
    )
    out = updater.download_and_verify(asset_good, tmp_path)
    assert out.exists() and out.read_bytes() == payload


def test_safe_extract_blocks_path_traversal_and_symlinks(tmp_path) -> None:
    bad_zip = tmp_path / "evil.zip"
    with zipfile.ZipFile(bad_zip, "w") as zf:
        zf.writestr("../escape.txt", "pwn")
    with pytest.raises(ValueError):
        updater._safe_extract_zip(bad_zip, tmp_path / "out_zip")

    bad_tar = tmp_path / "evil.tar.gz"
    with tarfile.open(bad_tar, "w:gz") as tf:
        ti = tarfile.TarInfo("../escape.sh")
        data = b"#!/bin/sh\n"
        ti.size = len(data)
        tf.addfile(ti, io.BytesIO(data))
    with pytest.raises(ValueError):
        updater._safe_extract_tar_gz(bad_tar, tmp_path / "out_tar")

    symlink_tar = tmp_path / "symlink.tar.gz"
    with tarfile.open(symlink_tar, "w:gz") as tf:
        ti = tarfile.TarInfo("link")
        ti.type = tarfile.SYMTYPE
        ti.linkname = "/etc/passwd"
        tf.addfile(ti)
    with pytest.raises(ValueError):
        updater._safe_extract_tar_gz(symlink_tar, tmp_path / "out_sym")


def test_apply_update_handlers_mocked(tmp_path, monkeypatch) -> None:
    app_dir = tmp_path / "app"
    app_dir.mkdir()
    pkg_exe = tmp_path / "setup.exe"
    pkg_exe.write_bytes(b"MZ")

    # source mode refuses auto overwrite
    res_src = updater.apply_update(pkg_exe, install_kind="source", app_dir=app_dir)
    assert res_src["started"] is False
    assert res_src["kind"] == "source"

    spawned: list[list[str]] = []
    monkeypatch.setattr(
        updater.subprocess, "Popen", lambda args, **_kw: spawned.append(list(args)) or object()
    )

    # windows_installer spawns /SP- /SILENT /CLOSEAPPLICATIONS /relaunch=1
    res_inst = updater.apply_update(
        pkg_exe, install_kind="windows_installer", app_dir=app_dir, restart=True
    )
    assert res_inst["started"] is True
    assert res_inst["should_exit"] is True
    assert "/SILENT" in spawned[-1] and "/relaunch=1" in spawned[-1]

    # linux_bundle extracts tarball cleanly and spawns sh helper
    tar_path = tmp_path / "JLU-DrCOM-NG-2.3.0-linux-x86_64.tar.gz"
    with tarfile.open(tar_path, "w:gz") as tf:
        data = b"ELF"
        ti = tarfile.TarInfo("JLU-DrCOM-NG-2.3.0/drcomd")
        ti.size = len(data)
        tf.addfile(ti, io.BytesIO(data))
    res_linux = updater.apply_update(tar_path, install_kind="linux_bundle", app_dir=app_dir)
    assert res_linux["started"] is True
    assert res_linux["should_exit"] is True
    assert spawned[-1][0] == "/bin/sh"


def _make_release_entry(
    tag: str,
    asset_names: list[str],
    *,
    draft: bool = False,
    prerelease: bool = False,
) -> dict:
    ver = tag.lstrip("v")
    assets = [
        {
            "name": name,
            "browser_download_url": f"https://github.com/example/{tag}/{name}",
            "size": 1234,
            "digest": f"sha256:{'d' * 64}" if name != "SHA256SUMS.txt" else "",
        }
        for name in asset_names
    ]
    return {
        "tag_name": tag,
        "name": tag,
        "body": f"Notes for {tag}",
        "published_at": "2026-11-27T00:00:00Z",
        "html_url": f"https://github.com/hZsFN/jlu-drcom-ng/releases/tag/{tag}",
        "draft": draft,
        "prerelease": prerelease,
        "assets": assets,
    }


def test_check_latest_release_skips_other_platform_and_prerelease(monkeypatch) -> None:
    releases_payload = json.dumps(
        [
            _make_release_entry(
                "v2.4.0",
                ["JLU-DrCOM-NG-2.4.0-setup.exe", "JLU-DrCOM-NG-2.4.0-linux-x86_64.tar.gz"],
                draft=True,
            ),
            _make_release_entry(
                "v2.3.0-rc1",
                ["JLU-DrCOM-NG-2.3.0-rc1-setup.exe", "JLU-DrCOM-NG-2.3.0-rc1-linux-x86_64.tar.gz"],
                prerelease=True,
            ),
            _make_release_entry(
                "v2.2.2",
                [
                    "JLU-DrCOM-NG-2.2.2-linux-x86_64.tar.gz",
                    "jlu-drcom-ng_2.2.2_amd64.deb",
                    "SHA256SUMS.txt",
                ],
            ),
            _make_release_entry(
                "v2.2.1",
                [
                    "JLU-DrCOM-NG-2.2.1-setup.exe",
                    "JLU-DrCOM-NG-2.2.1-windows-x64.zip",
                    "JLU-DrCOM-NG-2.2.1-linux-x86_64.tar.gz",
                    "SHA256SUMS.txt",
                ],
            ),
        ]
    ).encode("utf-8")

    win_zip_hash = "1" * 64
    requested_urls: list[str] = []

    def fake_urlopen(req, timeout=12.0):
        requested_urls.append(req.full_url)
        if req.full_url.endswith("/v2.2.1/SHA256SUMS.txt"):
            return _FakeResponse(
                f"{win_zip_hash}  JLU-DrCOM-NG-2.2.1-windows-x64.zip\n".encode("utf-8")
            )
        if req.full_url.endswith("/v2.2.2/SHA256SUMS.txt"):
            raise AssertionError("should not fetch SHA256SUMS.txt for skipped release")
        return _FakeResponse(releases_payload)

    monkeypatch.setattr(updater, "build_ssl_context", lambda: None)
    monkeypatch.setattr(updater.urllib.request, "urlopen", fake_urlopen)

    # Windows 2.2.1 must NOT be prompted to update by Linux-only v2.2.2
    has_upd, info = updater.check_latest_release(
        current_version="2.2.1", install_kind="windows_installer"
    )
    assert has_upd is False
    assert info.version == "2.2.1"

    # Windows 2.2.0 gets updated to v2.2.1 (with its SHA256SUMS.txt merged), not v2.2.2
    requested_urls.clear()
    has_upd_old, info_old = updater.check_latest_release(
        current_version="2.2.0", install_kind="windows_portable"
    )
    assert has_upd_old is True
    assert info_old.version == "2.2.1"
    asset_win = updater.select_asset(info_old, install_kind="windows_portable")
    assert asset_win is not None and asset_win.name == "JLU-DrCOM-NG-2.2.1-windows-x64.zip"
    assert not any("/v2.2.2/SHA256SUMS.txt" in u for u in requested_urls)

    # Source mode on Windows also respects platform assets
    monkeypatch.setattr(updater.sys, "platform", "win32")
    has_upd_src_win, info_src_win = updater.check_latest_release(
        current_version="2.2.1", install_kind="source"
    )
    assert has_upd_src_win is False
    assert info_src_win.version == "2.2.1"

    # Linux 2.2.1 DOES see Linux-only v2.2.2
    monkeypatch.setattr(updater.sys, "platform", "linux")
    has_upd_linux, info_linux = updater.check_latest_release(
        current_version="2.2.1", install_kind="linux_bundle", machine="x86_64"
    )
    assert has_upd_linux is True
    assert info_linux.version == "2.2.2"


def test_check_latest_release_no_matching_platform_reports_no_update(monkeypatch) -> None:
    linux_only = json.dumps(
        [_make_release_entry("v2.2.2", ["JLU-DrCOM-NG-2.2.2-linux-x86_64.tar.gz"])]
    ).encode("utf-8")
    monkeypatch.setattr(updater, "build_ssl_context", lambda: None)
    monkeypatch.setattr(
        updater.urllib.request, "urlopen", lambda req, timeout=12.0: _FakeResponse(linux_only)
    )

    for kind in ("windows_installer", "windows_portable"):
        has_upd, _info = updater.check_latest_release(current_version="2.2.1", install_kind=kind)
        assert has_upd is False

    monkeypatch.setattr(updater.sys, "platform", "win32")
    has_upd_win_src, _ = updater.check_latest_release(current_version="2.2.1", install_kind="source")
    assert has_upd_win_src is False

    # Reverse: Windows-only release checked from Linux
    windows_only = json.dumps(
        [_make_release_entry("v2.2.2", ["JLU-DrCOM-NG-2.2.2-setup.exe", "JLU-DrCOM-NG-2.2.2-windows-x64.zip"])]
    ).encode("utf-8")
    monkeypatch.setattr(
        updater.urllib.request, "urlopen", lambda req, timeout=12.0: _FakeResponse(windows_only)
    )
    monkeypatch.setattr(updater.sys, "platform", "linux")
    has_upd_lin, _ = updater.check_latest_release(
        current_version="2.2.1", install_kind="linux_bundle", machine="x86_64"
    )
    assert has_upd_lin is False
    has_upd_lin_src, _ = updater.check_latest_release(current_version="2.2.1", install_kind="source")
    assert has_upd_lin_src is False

    # Empty releases list
    monkeypatch.setattr(
        updater.urllib.request, "urlopen", lambda req, timeout=12.0: _FakeResponse(b"[]")
    )
    has_upd_empty, empty_info = updater.check_latest_release(current_version="2.2.1")
    assert has_upd_empty is False
    assert empty_info.version == "2.2.1"


def test_check_latest_release_mirror_single_object_and_404_fallback(monkeypatch) -> None:
    single_win_release = json.dumps(
        _make_release_entry("v2.3.0", ["JLU-DrCOM-NG-2.3.0-windows-x64.zip"])
    ).encode("utf-8")
    seen_urls: list[str] = []

    def fake_urlopen(req, timeout=12.0):
        seen_urls.append(req.full_url)
        if "/releases?per_page=" in req.full_url:
            raise urllib.error.HTTPError(req.full_url, 404, "Not Found", {}, None)
        return _FakeResponse(single_win_release)

    monkeypatch.setattr(updater, "build_ssl_context", lambda: None)
    monkeypatch.setattr(updater.urllib.request, "urlopen", fake_urlopen)
    has_upd_win, info_win = updater.check_latest_release(
        current_version="2.2.1",
        mirror_prefix="https://mirror.example.com",
        install_kind="windows_portable",
    )
    assert has_upd_win is True
    assert info_win.version == "2.3.0"
    assert seen_urls[0] == "https://mirror.example.com/" + updater.RELEASES_API
    assert seen_urls[1] == "https://mirror.example.com/" + updater.LATEST_RELEASE_API

    # Same single-object fallback must still refuse update on Linux when no Linux asset exists
    has_upd_lin, _ = updater.check_latest_release(
        current_version="2.2.1",
        mirror_prefix="https://mirror.example.com",
        install_kind="linux_bundle",
        machine="x86_64",
    )
    assert has_upd_lin is False


def _sample_pem_bytes() -> bytes:
    import certifi

    return Path(certifi.where()).read_bytes()


def _isolate_linux_ssl_env(monkeypatch, tmp_path: Path) -> None:
    monkeypatch.setattr(updater.sys, "platform", "linux")
    for var in ("SSL_CERT_FILE", "SSL_CERT_DIR", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE"):
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setattr(
        updater.ssl,
        "get_default_verify_paths",
        lambda: SimpleNamespace(
            cafile=None,
            capath=None,
            openssl_cafile_env="SSL_CERT_FILE",
            openssl_cafile=str(tmp_path / "missing-host" / "cert.pem"),
            openssl_capath_env="SSL_CERT_DIR",
            openssl_capath=str(tmp_path / "missing-host" / "certs"),
        ),
    )
    monkeypatch.setattr(updater, "LINUX_CA_BUNDLE_FILES", ())
    monkeypatch.setattr(updater, "LINUX_CA_DIRS", ())


def test_build_ssl_context_linux_env_overrides_and_invalid_ignored(tmp_path, monkeypatch) -> None:
    _isolate_linux_ssl_env(monkeypatch, tmp_path)
    pem_data = _sample_pem_bytes()

    # 1. Valid SSL_CERT_FILE is honored
    custom_ca = tmp_path / "custom-ca.pem"
    custom_ca.write_bytes(pem_data)
    monkeypatch.setenv("SSL_CERT_FILE", str(custom_ca))
    ctx = updater.build_ssl_context()
    assert isinstance(ctx, ssl.SSLContext)
    assert ctx.verify_mode == ssl.CERT_REQUIRED
    assert ctx.check_hostname is True
    assert ctx.cert_store_stats()["x509"] > 0

    # 2. Invalid/nonexistent SSL_CERT_FILE is ignored and REQUESTS_CA_BUNDLE is used
    req_ca = tmp_path / "requests-ca.pem"
    req_ca.write_bytes(pem_data)
    monkeypatch.setenv("SSL_CERT_FILE", str(tmp_path / "does-not-exist.pem"))
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", str(req_ca))
    calls: list[dict] = []
    real_create = ssl.create_default_context

    def spy_create(**kw):
        calls.append(dict(kw))
        return real_create(**kw)

    monkeypatch.setattr(updater.ssl, "create_default_context", spy_create)
    updater.build_ssl_context()
    assert calls[-1] == {"cafile": str(req_ca)}

    # 3. Corrupt SSL_CERT_FILE is ignored and falls back to distro CA bundle
    monkeypatch.delenv("REQUESTS_CA_BUNDLE", raising=False)
    bad_ca = tmp_path / "corrupt.pem"
    bad_ca.write_text("not-a-valid-certificate", encoding="utf-8")
    monkeypatch.setenv("SSL_CERT_FILE", str(bad_ca))
    fedora_ca = tmp_path / "ca-bundle.crt"
    fedora_ca.write_bytes(pem_data)
    monkeypatch.setattr(updater, "LINUX_CA_BUNDLE_FILES", (str(fedora_ca),))
    calls.clear()
    ctx2 = updater.build_ssl_context()
    assert ctx2.cert_store_stats()["x509"] > 0
    assert {"cafile": str(fedora_ca)} in calls

    # 4. Valid SSL_CERT_DIR is honored
    monkeypatch.delenv("SSL_CERT_FILE", raising=False)
    cert_dir = tmp_path / "ssl-dir"
    cert_dir.mkdir()
    monkeypatch.setenv("SSL_CERT_DIR", str(cert_dir))
    calls.clear()
    updater.build_ssl_context()
    assert calls[-1] == {"capath": str(cert_dir)}


def test_build_ssl_context_linux_distro_bundles_dirs_and_certifi_fallback(tmp_path, monkeypatch) -> None:
    _isolate_linux_ssl_env(monkeypatch, tmp_path)
    pem_data = _sample_pem_bytes()

    real_create = ssl.create_default_context
    calls: list[dict] = []

    def spy_create(**kw):
        calls.append(dict(kw))
        return real_create(**kw)

    monkeypatch.setattr(updater.ssl, "create_default_context", spy_create)

    # Distro fallback across Debian / Fedora / Arch / openSUSE when build-host default paths are absent
    missing_debian = tmp_path / "etc" / "ssl" / "certs" / "ca-certificates.crt"
    arch_bundle = tmp_path / "etc" / "ca-certificates" / "extracted" / "tls-ca-bundle.pem"
    arch_bundle.parent.mkdir(parents=True)
    arch_bundle.write_bytes(pem_data)
    monkeypatch.setattr(
        updater,
        "LINUX_CA_BUNDLE_FILES",
        (str(missing_debian), str(arch_bundle)),
    )
    ctx = updater.build_ssl_context()
    assert ctx.cert_store_stats()["x509"] > 0
    assert calls[-1] == {"cafile": str(arch_bundle)}

    # Unhashed empty/plain directory must be skipped, falling back to hashed dir or certifi
    monkeypatch.setattr(updater, "LINUX_CA_BUNDLE_FILES", ())
    unhashed_dir = tmp_path / "unhashed"
    unhashed_dir.mkdir()
    (unhashed_dir / "readme.txt").write_text("no hashes", encoding="utf-8")
    hashed_dir = tmp_path / "hashed"
    hashed_dir.mkdir()
    (hashed_dir / "deadbeef.0").write_bytes(pem_data)
    monkeypatch.setattr(updater, "LINUX_CA_DIRS", (str(unhashed_dir), str(hashed_dir)))
    calls.clear()
    updater.build_ssl_context()
    assert calls[-1] == {"capath": str(hashed_dir)}

    # When neither system bundle nor hashed dir exists, fall back to certifi
    monkeypatch.setattr(updater, "LINUX_CA_DIRS", (str(unhashed_dir),))
    calls.clear()
    ctx_certifi = updater.build_ssl_context()
    assert ctx_certifi.cert_store_stats()["x509"] > 0
    assert calls[-1]["cafile"].endswith("cacert.pem")

    # Python's default openssl_cafile is honored even when broken SSL_CERT_FILE shadows paths.cafile
    default_ca = tmp_path / "python-default.pem"
    default_ca.write_bytes(pem_data)
    monkeypatch.setenv("SSL_CERT_FILE", str(tmp_path / "nonexistent-override.pem"))
    monkeypatch.setattr(
        updater.ssl,
        "get_default_verify_paths",
        lambda: SimpleNamespace(
            cafile=None,
            capath=None,
            openssl_cafile_env="SSL_CERT_FILE",
            openssl_cafile=str(default_ca),
            openssl_capath_env="SSL_CERT_DIR",
            openssl_capath=str(tmp_path / "missing-dir"),
        ),
    )
    calls.clear()
    ctx_default = updater.build_ssl_context()
    assert ctx_default.cert_store_stats()["x509"] > 0
    assert calls[-1] == {"cafile": str(default_ca)}

    # Graceful fallback to default SSLContext if certifi is not installed and no bundles exist
    monkeypatch.delenv("SSL_CERT_FILE", raising=False)
    monkeypatch.setattr(
        updater.ssl,
        "get_default_verify_paths",
        lambda: SimpleNamespace(
            cafile=None,
            capath=None,
            openssl_cafile_env="SSL_CERT_FILE",
            openssl_cafile=str(tmp_path / "missing.pem"),
            openssl_capath_env="SSL_CERT_DIR",
            openssl_capath=str(tmp_path / "missing-dir"),
        ),
    )
    monkeypatch.setattr(updater, "_certifi_cafile", lambda: None)
    calls.clear()
    ctx_last = updater.build_ssl_context()
    assert isinstance(ctx_last, ssl.SSLContext)
    assert calls[-1] == {}


def test_linux_packaging_declares_ca_certificates_without_hardcoded_cert_paths() -> None:
    import sys

    root = Path(__file__).resolve().parent.parent
    tools_dir = str(root / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    import make_linux_packages as mlp

    deb_ctrl = mlp.render_deb_control(version="2.2.2", deb_arch="amd64", installed_kb=1024)
    arch_info = mlp.render_arch_pkginfo(version="2.2.2", arch="x86_64", installed_bytes=1024)
    spec_text = (root / "installer" / "linux" / "jlu-drcom-ng.spec.in").read_text(encoding="utf-8")
    pkgbuild_text = (root / "installer" / "linux" / "PKGBUILD.in").read_text(encoding="utf-8")
    install_sh = (root / "installer" / "linux" / "install.sh").read_text(encoding="utf-8")

    assert "ca-certificates" in deb_ctrl
    assert "depend = ca-certificates" in arch_info
    assert "ca-certificates" in spec_text
    assert "ca-certificates" in pkgbuild_text
    assert "SSL_CERT_FILE" not in install_sh
    assert "ca-certificates.crt" not in install_sh


def test_urlopen_passes_ssl_context_when_supported(tmp_path, monkeypatch) -> None:
    seen_contexts: list[object] = []

    def fake_urlopen_with_ctx(req, timeout=12.0, context=None):
        seen_contexts.append(context)
        return _FakeResponse(b"[]")

    monkeypatch.setattr(updater.urllib.request, "urlopen", fake_urlopen_with_ctx)
    has_upd, _ = updater.check_latest_release(current_version="2.2.1")
    assert has_upd is False
    assert len(seen_contexts) == 1
    assert isinstance(seen_contexts[0], ssl.SSLContext)

    payload = b"verified-payload"
    digest = hashlib.sha256(payload).hexdigest()
    monkeypatch.setattr(
        updater.urllib.request,
        "urlopen",
        lambda req, timeout=120.0, context=None: (
            seen_contexts.append(context) or _FakeResponse(payload)
        ),
    )
    asset = updater.ReleaseAsset(
        name="app.tar.gz", url="https://example.com/app.tar.gz", size=len(payload), sha256=digest
    )
    out = updater.download_and_verify(asset, tmp_path)
    assert out.exists()
    assert len(seen_contexts) == 2
    assert isinstance(seen_contexts[1], ssl.SSLContext)
