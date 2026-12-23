"""Write Mozilla's root certificates as a PEM bundle for the Enroute image.

Run it in Enroute's checkout after `cargo fetch --locked`:

  python3 scripts/root_certificates.py OUTPUT_DIR

Enroute reads the system's root certificates when it opens a TLS connection,
such as to an object store, and the image has no system. They come from the webpki-root-certs crate
at the version and checksum in Enroute's Cargo.lock, although Enroute itself
does not link that crate on Linux. OUTPUT_DIR gets ca-certificates.crt and the
crate's license, CDLA-Permissive-2.0 (ADR-0033).
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import shutil
import ssl
import subprocess
import sys

CRATE = "webpki-root-certs"
LICENSE = "CDLA-Permissive-2.0"
ENTRY = "CertificateDer::from_slice("
CERTIFICATE = re.compile(
    r'CertificateDer::from_slice\(b"((?:\\x[0-9A-F]{2})+)"\)')


def bundle(source: str) -> str:
    """Return the certificates in the crate's source as PEM."""
    certificates = [
        bytes.fromhex(match.replace("\\x", ""))
        for match in CERTIFICATE.findall(source)
    ]
    if not certificates or len(certificates) != source.count(ENTRY):
        raise ValueError(f"{CRATE} changed its format")
    pem = "".join(map(ssl.DER_cert_to_PEM_cert, certificates))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cadata=pem)
    if len(context.get_ca_certs()) != len(certificates):
        raise ValueError("Not every certificate is a distinct root certificate")
    return pem


def main(output: Path) -> None:
    metadata = json.loads(subprocess.run(
        ["cargo", "metadata", "--locked", "--offline", "--format-version", "1"],
        check=True, stdout=subprocess.PIPE).stdout)
    [crate] = [p for p in metadata["packages"] if p["name"] == CRATE]
    if crate["license"] != LICENSE:
        raise ValueError(f"{CRATE} is now under {crate['license']}")
    root = Path(crate["manifest_path"]).parent
    pem = bundle((root / "src/lib.rs").read_text(encoding="utf-8"))
    output.mkdir(parents=True)
    (output / "ca-certificates.crt").write_text(pem)
    shutil.copy(root / "LICENSE", output / "LICENSE")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: root_certificates.py OUTPUT_DIR")
    main(Path(sys.argv[1]))
