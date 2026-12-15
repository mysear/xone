import hashlib
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_fixed_prefix as prefix


class FixedBasePrefixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with tarfile.open(prefix.ARCHIVE, mode='r:gz') as archive:
            cls.files = {item.name: archive.extractfile(item).read() for item in archive}

    def test_sealed_prefix(self):
        records = prefix.verify_archive(prefix.ARCHIVE, prefix.ARCHIVE_SHA256)
        self.assertEqual(set(records), {(s, h) for s in prefix.SOURCES.values() for h in prefix.BLOCKS})
        self.assertEqual(prefix.pack(self.files), prefix.pack(dict(reversed(self.files.items()))))

    def test_bad_archive(self):
        with self.assertRaisesRegex(ValueError, 'PREFIX_DIGEST'):
            prefix.verify_archive(prefix.ARCHIVE, '0' * 64)
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / 'extra.tar.gz'
            raw = prefix.pack({**self.files, 'extra': b'1'})
            path.write_bytes(raw)
            with self.assertRaisesRegex(ValueError, 'PREFIX_MEMBER'):
                prefix.verify_archive(path, hashlib.sha256(raw).hexdigest())

    def test_reject_request_id_coercion(self):
        manifest = json.loads(self.files['capture.json'])
        manifest['sources']['base']['rpc'][0]['request']['id'] = True
        with self.assertRaisesRegex(ValueError, 'PREFIX_REQUEST'):
            prefix.verify_files({**self.files, 'capture.json': json.dumps(manifest).encode()})

    def test_reject_reordered_receipts_even_if_digest_recomputed(self):
        manifest = json.loads(self.files['capture.json'])
        item = manifest['sources']['base']['rpc'][1]
        receipts = json.loads(self.files[item['path']])
        receipts['result'].reverse()
        raw = json.dumps(receipts).encode()
        item.update(bytes=len(raw), sha256=hashlib.sha256(raw).hexdigest())
        with self.assertRaisesRegex(ValueError, 'PREFIX_TRANSACTION'):
            prefix.verify_files({**self.files, 'capture.json': json.dumps(manifest).encode(), item['path']: raw})
