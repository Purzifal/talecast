"""Makes downloads.json, the list of everything Talecast can download.

Only needed when changing versions:  python tools/downloads.py pylock.toml 20261215
where the number is a release of python-build-standalone, and pylock.toml comes from:
  uv pip compile --python-version 3.12 --python-platform windows --torch-backend cu132
     --format pylock.toml -o pylock.toml tools/requirements.txt

Sizes, checksums and licences come from the sites themselves.
"""

import json
import re
import sys
import tomllib
import urllib.request
from pathlib import Path

PYTHON = "https://api.github.com/repos/astral-sh/python-build-standalone/releases/tags/"
PYTHON_RELEASE, PYTHON_VERSION = sys.argv[2], "3.12.16"
MODELS = [
    ("audiobooks", "facebook/wav2vec2-base-960h", "22aad52d435eb6dbaf354bdad9b0da84ce7d6156", "wav2vec2",
     "Listens to an audiobook, to match it to its text", "Apache-2.0"),
    ("voices", "openbmb/VoxCPM2", "7936080b41163874f38610f46f438e2c0757f9fd", "VoxCPM2",
     "The voice model, which reads aloud in your trained voices", "Apache-2.0"),
]  # fmt: skip
# Installed by default, but never used by Talecast.
UNUSED = set("""annotated-doc click cuda-toolkit fsspec hf-xet markdown-it-py mdurl networkx nvidia-curand
nvidia-cusparselt-cu13 pycparser pygments rich setuptools shellingham tomlkit typer""".split())
WHAT = {
    "torch": "Runs the models",
    "transformers": "Runs the matching model, and prepares text for the voice model",
    "av": "Opens audiobook files, and reads their details and covers",
    "numpy": "Fast sums",
    "soundfile": "Reads and writes sound files",
    "safetensors": "Opens model and voice files",
    "tokenizers": "Divides text into pieces for the voice model",
    "einops": "Used by the voice model",
    "pydantic": "Used by the voice model",
    "msvc-runtime": "Microsoft files that the other parts need, in case Windows does not have them",
}


def ask(url):
    with urllib.request.urlopen(url) as reply:
        return json.load(reply)


def size(url):
    with urllib.request.urlopen(urllib.request.Request(url, method="HEAD")) as reply:
        return int(reply.headers["Content-Length"])


def licence(info):
    if info.get("license_expression"):
        return info["license_expression"]
    named = [c.split("::")[-1].strip() for c in info.get("classifiers") or [] if c.startswith("License ::")]
    named = [n for n in named if n != "OSI Approved"]
    short = (info.get("license") or "").strip().split("\n")[0][:60]
    return ", ".join(named) or short or "See its page"


files = []
name = f"cpython-{PYTHON_VERSION}+{PYTHON_RELEASE}-x86_64-pc-windows-msvc-install_only_stripped.tar.gz"
asset = next(a for a in ask(PYTHON + PYTHON_RELEASE)["assets"] if a["name"] == name)
files.append({
    "part": "audiobooks", "name": "Python " + PYTHON_VERSION, "what": "Runs the helper programs. Only Talecast uses this copy",
    "url": asset["browser_download_url"], "size": asset["size"], "sha256": asset["digest"].removeprefix("sha256:"),
    "licence": "PSF-2.0", "to": "engine/python", "kind": "python",
})  # fmt: skip

packages = [p for p in tomllib.loads(Path(sys.argv[1]).read_text())["packages"] if p["name"] not in UNUSED]
wanted_by = {}
found = {}
for package in packages:
    version = package["version"].split("+")[0]
    try:
        info = ask(f"https://pypi.org/pypi/{package['name']}/{version}/json")["info"]
    except urllib.error.HTTPError:
        info = ask(f"https://pypi.org/pypi/{package['name']}/json")["info"]
    found[package["name"]] = info
    for need in info.get("requires_dist") or []:
        if "extra ==" not in need:
            wanted_by.setdefault(re.sub(r"[-_.]+", "-", re.match(r"[\w.-]+", need)[0]).lower(), package["name"])
for package in packages:
    key = package["name"]
    # The general version of a package can lack the files it needs on Windows.
    wheel = max(package["wheels"], key=lambda w: "win_amd64" in w["url"])
    graphics = key.startswith(("nvidia-", "cuda-"))
    what = WHAT.get(key) or ("Lets the models use an NVIDIA graphics card" if graphics else f"Needed by {wanted_by.get(key, 'torch')}")
    files.append({
        "part": "audiobooks", "name": f"{key} {package['version']}", "what": what, "url": wheel["url"],
        "size": wheel.get("size") or size(wheel["url"]), "sha256": wheel["hashes"]["sha256"],
        "licence": "NVIDIA's own terms, not open source" if key.startswith("nvidia-")
        else "Microsoft's own terms, not open source" if key == "msvc-runtime" else licence(found[key]), "to": "engine/python", "kind": "package",
    })  # fmt: skip

for part, model, revision, folder, what, terms in MODELS:
    for item in ask(f"https://huggingface.co/api/models/{model}/revision/{revision}?blobs=true")["siblings"]:
        name = item["rfilename"]
        if re.search(r"^\.|/|README|\.(bin|h5|msgpack)$", name):
            continue
        # Only the matching itself is used from this model, not its text tools.
        if folder == "wav2vec2" and name in ("feature_extractor_config.json", "special_tokens_map.json", "tokenizer_config.json"):
            continue
        url = f"https://huggingface.co/{model}/resolve/{revision}/{name}"
        if item.get("lfs"):
            check = item["lfs"]["sha256"]
        else:
            import hashlib

            with urllib.request.urlopen(url) as reply:
                check = hashlib.sha256(reply.read()).hexdigest()
        files.append({
            "part": part, "name": f"{folder}/{name}", "what": what, "url": url, "size": item["size"],
            "sha256": check, "licence": terms, "to": f"models/{folder}/{name}", "kind": "file",
        })  # fmt: skip

Path("downloads.json").write_text(json.dumps(files, indent=1) + "\n", encoding="utf-8")
for part in ("audiobooks", "voices"):
    mine = [f for f in files if f["part"] == part]
    print(part, len(mine), "files", round(sum(f["size"] for f in mine) / 1e9, 2), "GB")
