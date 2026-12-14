#!/usr/bin/env python3
"""Check a .wmplug against the rules wmusic documents in docs/PLUGINS.md.

This mirrors the host's package extractor and manifest validator, plus the
fixed contract for this plugin (id, ability, hosts, loopback port, exports).
The one rule the current wmusic source cannot yet check is the `library`
ability itself: the host job adding it is separate. Everything else is the
same bound the host enforces, so a failure here is a real install failure.

Usage: python3 tools/check_package.py dist/spotify-import.wmplug
"""

import json
import sys
import zipfile
from pathlib import Path

MAX_ENTRIES = 50
MAX_TOTAL = 50 * 1024 * 1024
MAX_MANIFEST = 256 * 1024
MAX_WASM = 32 * 1024 * 1024
MAX_ASSET = 8 * 1024 * 1024

PLUGIN_ID = "spotify-import"
ABILITIES = {"library"}  # the host job in flight adds this variant
ABILITIES_TODAY = {"metadata", "audio", "lyrics", "scrobble"}
DOMAINS = [
    "accounts.spotify.com",
    "api.spotify.com",
    "api-partner.spotify.com",
    "open.spotify.com",
]
PORT = 43821
# The host's `web_login` door: one cookie from the normal Spotify login.
WEB_LOGIN_URL = (
    "https://accounts.spotify.com/en/login?continue=https%3A%2F%2Fopen.spotify.com%2F"
)
WEB_LOGIN_COOKIES = ["sp_dc"]
WEB_LOGIN_DOMAIN = "spotify.com"
EXPORTS = [
    "library_setup",
    "library_configure",
    "library_logged_in",
    "library_login",
    "library_logout",
    "library_lists",
    "library_tracks",
    "set_client_id",
]

failures = []


def fail(message):
    failures.append(message)
    print(f"FAIL {message}")


def semver(text):
    core = text.split("-")[0].split("+")[0].split(".")
    return len(core) == 3 and all(part.isdigit() for part in core)


def valid_domain(pattern):
    host = pattern[2:] if pattern.startswith("*.") else pattern
    if not host or any(ch in host for ch in "/:*"):
        return False
    return all(part for part in host.split("."))


def leb(data, at):
    result = 0
    shift = 0
    while True:
        if at >= len(data):
            raise ValueError("truncated LEB128")
        byte = data[at]
        at += 1
        result |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return result, at
        shift += 7


def wasm_sections(data):
    """Exported names and imports (module, field, param/result types)."""
    if data[:4] != b"\x00asm":
        raise ValueError("not a wasm module")
    at = 8
    found = []
    imports = []
    types = []
    while at < len(data):
        section = data[at]
        at += 1
        size, at = leb(data, at)
        end = at + size
        if section == 1:
            count, p = leb(data, at)
            for _ in range(count):
                p += 1  # 0x60 function form
                nparams, p = leb(data, p)
                params = list(data[p : p + nparams])
                p += nparams
                nresults, p = leb(data, p)
                results = list(data[p : p + nresults])
                p += nresults
                types.append((params, results))
        elif section == 2:
            count, p = leb(data, at)
            for _ in range(count):
                mlen, p = leb(data, p)
                module = data[p : p + mlen].decode("utf-8")
                p += mlen
                flen, p = leb(data, p)
                field = data[p : p + flen].decode("utf-8")
                p += flen
                kind = data[p]
                p += 1
                index, p = leb(data, p)
                if kind == 0:
                    imports.append((module, field, types[index]))
        elif section == 7:
            count, at = leb(data, at)
            for _ in range(count):
                length, at = leb(data, at)
                name = data[at : at + length].decode("utf-8")
                at += length
                at += 1  # kind
                _, at = leb(data, at)  # index
                found.append(name)
        at = end
    return found, imports


# Extism host functions the PDK passes as (i64 pointer) -> i64 pointer; log has
# no return. If these do not match, the module cannot even instantiate.
DOORS = {
    "http_request": (1, True),
    "storage_get": (1, True),
    "storage_put": (1, True),
    "storage_remove": (1, True),
    "random_bytes": (1, True),
    "oauth_loopback": (1, True),
    "web_login": (1, True),
    "log": (1, False),
}


def main(path):
    package = Path(path)
    if not package.is_file():
        fail(f"no package at {package}")
        return

    data = package.read_bytes()
    print(f"package  {package}  {len(data)} bytes")

    with zipfile.ZipFile(package) as archive:
        infos = archive.infolist()
        print(f"entries  {len(infos)}")
        if len(infos) > MAX_ENTRIES:
            fail(f"too many entries: {len(infos)} > {MAX_ENTRIES}")
        seen = set()
        total = 0
        names = []
        for info in infos:
            name = info.filename
            names.append(name)
            if name in seen:
                fail(f"duplicate entry {name}")
            seen.add(name)
            if "\\" in name or name.startswith("/") or "\x00" in name:
                fail(f"unsafe name {name!r}")
            if any(part in ("", ".", "..") for part in name.split("/")):
                fail(f"unsafe name {name!r}")
            if name not in ("plugin.json", "plugin.wasm", "LICENSE", "README.md") and not name.startswith(
                "assets/"
            ):
                fail(f"entry not allowed by the host: {name}")
            if info.is_dir():
                continue
            cap = {
                "plugin.json": MAX_MANIFEST,
                "plugin.wasm": MAX_WASM,
            }.get(name, MAX_ASSET)
            if info.file_size > cap:
                fail(f"{name} is {info.file_size} bytes, over the {cap} cap")
            total += info.file_size
        if total > MAX_TOTAL:
            fail(f"uncompressed size {total} over {MAX_TOTAL}")
        contents = {name: archive.read(name) for name in names if not name.endswith("/")}

    if "plugin.json" not in contents:
        fail("package has no plugin.json")
        return
    if "plugin.wasm" not in contents:
        fail("package has no plugin.wasm")
        return

    try:
        manifest = json.loads(contents["plugin.json"].decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        fail(f"plugin.json is not UTF-8 JSON: {error}")
        return

    print(
        "manifest "
        f"id={manifest.get('id')} version={manifest.get('version')} "
        f"api={manifest.get('api_version')} abilities={manifest.get('abilities')} "
        f"domains={manifest.get('capabilities', {}).get('http_domains')} "
        f"web_login={manifest.get('capabilities', {}).get('web_login')}"
    )

    if manifest.get("id") != PLUGIN_ID:
        fail(f"id must be {PLUGIN_ID!r}")
    if not manifest.get("name"):
        fail("name is empty")
    if not semver(str(manifest.get("version", ""))):
        fail("version is not semver")
    if not semver(str(manifest.get("api_version", ""))):
        fail("api_version is not semver")
    elif str(manifest["api_version"]).split(".")[0] != "1":
        fail("api_version major is not 1")
    abilities = set(manifest.get("abilities") or [])
    if not abilities:
        fail("no abilities")
    if abilities != ABILITIES:
        fail(f"abilities must be {sorted(ABILITIES)}, got {sorted(abilities)}")
    if not abilities <= ABILITIES_TODAY | ABILITIES:
        fail(f"unknown abilities {sorted(abilities - ABILITIES_TODAY - ABILITIES)}")

    caps = manifest.get("capabilities") or {}
    domains = caps.get("http_domains") or []
    for domain in domains:
        if not valid_domain(str(domain)):
            fail(f"bad http domain {domain!r}")
    if set(domains) != set(DOMAINS):
        fail(f"http_domains must be exactly {DOMAINS}, got {domains}")
    if caps.get("storage") is not True:
        fail("storage must be true (tokens live there)")
    if caps.get("tools"):
        fail("this plugin needs no external tools")
    if caps.get("open_browser") not in (False, None):
        fail("login uses the loopback door, not open_browser")
    loopback = caps.get("oauth_loopback") or {}
    if loopback.get("port") != PORT:
        fail(f"oauth_loopback.port must be {PORT}, got {loopback.get('port')!r}")
    if isinstance(loopback.get("port"), int) and loopback["port"] < 1024:
        fail("oauth_loopback.port must not be privileged (host minimum 1024)")

    login = caps.get("web_login") or {}
    if login.get("url") != WEB_LOGIN_URL:
        fail(f"web_login.url must be {WEB_LOGIN_URL!r}, got {login.get('url')!r}")
    if login.get("cookies") != WEB_LOGIN_COOKIES:
        fail(
            "web_login.cookies must be "
            f"{WEB_LOGIN_COOKIES}, got {login.get('cookies')!r}"
        )
    if login.get("domain") != WEB_LOGIN_DOMAIN:
        fail(
            f"web_login.domain must be {WEB_LOGIN_DOMAIN!r}, got {login.get('domain')!r}"
        )

    wasm = contents["plugin.wasm"]
    try:
        exports, imports = wasm_sections(wasm)
    except ValueError as error:
        fail(f"plugin.wasm: {error}")
        return
    missing = [name for name in EXPORTS if name not in exports]
    if missing:
        fail(f"missing exports: {missing}")
    seen = {field: (params, results) for module, field, (params, results) in imports if module == "extism:host/user"}
    for door, (arity, returns) in DOORS.items():
        if door not in seen:
            fail(f"plugin.wasm does not import the {door} door")
            continue
        params, results = seen[door]
        if len(params) != arity or params != [0x7E] * arity:
            fail(f"{door} takes {params}, expected {arity} i64")
        if bool(results) != returns:
            fail(f"{door} returns {results}, expected {'i64' if returns else 'nothing'}")
    extra = sorted(set(seen) - set(DOORS))
    if extra:
        fail(f"undeclared host imports: {extra}")
    print(f"exports  {', '.join(sorted(exports))}")
    print(f"imports  {', '.join(sorted(seen))}")
    print(f"wasm     {len(wasm)} bytes")

    if failures:
        print(f"\n{len(failures)} problem(s)")
        sys.exit(1)
    print("\nOK: package, manifest and exports match the host rules")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: check_package.py <file.wmplug>")
    main(sys.argv[1])
