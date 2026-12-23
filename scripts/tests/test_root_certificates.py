"""Test the root certificate bundle without the crate it is made from."""

import importlib.util
from pathlib import Path
import ssl
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "root_certificates", ROOT / "scripts" / "root_certificates.py",
)
assert SPEC is not None and SPEC.loader is not None
CERTIFICATES = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CERTIFICATES)


class RootCertificateTests(unittest.TestCase):
    def test_a_changed_format_or_an_invalid_certificate_is_refused(self) -> None:
        valid = 'CertificateDer::from_slice(b"\\x30\\x00"),\n'
        for source in (
            "",
            'CertificateDer::from_slice(b"0\\x82"),',
            valid + "CertificateDer::from_slice(include_bytes!(\"a.der\")),",
            valid,
        ):
            with self.subTest(source), self.assertRaises(
                (ValueError, ssl.SSLError),
            ):
                CERTIFICATES.bundle(source)


if __name__ == "__main__":
    unittest.main()
