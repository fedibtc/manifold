#!/usr/bin/env python3
"""Convert local, single-platform Docker archives into one OCI layout tar.

    build-oci-archive.py image.tar amd64=app-amd64.tar arm64=app-arm64.tar

The release job runs this on the build machine. No registry or credentials.
Even one platform gets an index; no architecture tags are needed.
"""

import argparse
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile


INDEX = "application/vnd.oci.image.index.v1+json"


def index(children):
    return json.dumps(
        {"schemaVersion": 2, "mediaType": INDEX, "manifests": children},
        separators=(",", ":"),
        sort_keys=True,
    ).encode()


def build(output, images, tmp):
    # Minimal build environments may not have /etc/containers/policy.json.
    # The only sources are the unsigned Docker archives just built here.
    policy = tmp / "policy.json"
    policy.write_text(json.dumps({
        "default": [{"type": "reject"}],
        "transports": {"docker-archive": {"": [{"type": "insecureAcceptAnything"}]}},
    }))

    children = []
    blobs: dict[str, Path] = {}
    for arch, image in sorted(images.items()):
        layout = tmp / arch
        subprocess.run([
            "skopeo", "--policy", str(policy), "copy", "--format", "oci",
            f"docker-archive:{image.resolve()}", f"oci:{layout}",
        ], check=True)

        def blob(desc):
            digest = desc["digest"]
            if not re.fullmatch("sha256:[0-9a-f]{64}", digest):
                raise ValueError("expected a sha256 descriptor")
            path = f"blobs/sha256/{digest[7:]}"
            return blobs.setdefault(path, layout / path)

        (child,) = json.loads((layout / "index.json").read_bytes())["manifests"]
        if child["mediaType"] != "application/vnd.oci.image.manifest.v1+json":
            raise ValueError("expected one OCI image per Docker archive")
        def read(desc):
            return json.loads((layout / f"blobs/sha256/{desc['digest'][7:]}").read_bytes())

        def write(data):
            digest = hashlib.sha256(data).hexdigest()
            (layout / f"blobs/sha256/{digest}").write_bytes(data)
            return {"digest": f"sha256:{digest}", "size": len(data)}

        # skopeo drops what OCI does not define, such as the health check that
        # Docker reads. Put the image's own config back.
        manifest = read(child)
        with tarfile.open(image) as tar:
            def member(name):
                file = tar.extractfile(name)
                if file is None:
                    raise ValueError(f"{image}: {name} is not a file")
                return file.read()

            (entry,) = json.loads(member("manifest.json"))
            original = member(entry["Config"])
        config = json.loads(original)
        if config["rootfs"] != read(manifest["config"])["rootfs"]:
            raise ValueError(f"{image}: the config and the layers disagree")
        manifest["config"].update(write(original))
        child.update(write(json.dumps(manifest, separators=(",", ":")).encode()))
        blob(child)
        blob(manifest["config"])
        if (config["os"], config["architecture"]) != ("linux", arch):
            raise ValueError(f"{image} is not a linux/{arch} image")
        for layer in manifest["layers"]:
            blob(layer)
        desc = {k: child[k] for k in ("mediaType", "digest", "size")}
        children.append({**desc, "platform": {"architecture": arch, "os": "linux"}})

    payload = index(children)
    digest = hashlib.sha256(payload).hexdigest()
    root = index([{"mediaType": INDEX, "size": len(payload), "digest": f"sha256:{digest}"}])
    # Stable order and headers, files only, no pax extensions or compression.
    with tarfile.open(output, "w", format=tarfile.USTAR_FORMAT) as tar:
        def add(path, data, size):
            header = tarfile.TarInfo(path)
            header.size = size
            tar.addfile(header, data)

        for name, data in [
            ("oci-layout", b'{"imageLayoutVersion":"1.0.0"}'),
            ("index.json", root),
            (f"blobs/sha256/{digest}", payload),
        ]:
            add(name, io.BytesIO(data), len(data))
        for name, path in sorted(blobs.items()):
            with path.open("rb") as f:
                add(name, f, path.stat().st_size)
    print(f"{output}: {output.stat().st_size} bytes, index sha256:{digest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("images", nargs="+", metavar="ARCH=FILE")
    args = parser.parse_args()
    images = {}
    for image in args.images:
        arch, _, path = image.partition("=")
        if arch not in ("amd64", "arm64") or arch in images or not path:
            parser.error("expected one amd64=FILE and/or one arm64=FILE")
        images[arch] = Path(path)
    with tempfile.TemporaryDirectory() as tmp:
        build(args.output, images, Path(tmp))
