# SPDX-License-Identifier: MPL-2.0

import struct
import unittest

from tools.riscv.tests.native.kernel import verify


def artifact(name, kind):
    path = ("release/" if kind == "proc-macro" else verify.BARE_METAL) + name
    return {
        "reason": "compiler-artifact",
        "target": {"name": name, "kind": [kind]},
        "fresh": False,
        "filenames": [path],
        "executable": path if kind == "bin" else None,
    }


class KernelTests(unittest.TestCase):
    def test_clean_target_and_host_builds(self):
        records = [artifact(name, "lib") for name in verify.REQUIRED]
        records += [
            artifact(verify.BINARY, "bin"),
            artifact("component_macro", "proc-macro"),
            {"reason": "build-finished", "success": True},
        ]
        self.assertEqual(verify.check_artifacts(records), (7, 1))
        for i in range(len(records)):
            with self.subTest(index=i), self.assertRaises(ValueError):
                verify.check_artifacts(records[:i] + records[i + 1 :])
        records[0]["fresh"] = True
        with self.assertRaisesRegex(ValueError, "reused"):
            verify.check_artifacts(records)

    def test_rebuild_requires_new_kernel_and_link(self):
        names = {"aster_core", "asterinas", verify.BINARY}
        records = [artifact(name, "lib") for name in verify.REQUIRED]
        records += [artifact(verify.BINARY, "bin"), artifact("component_macro", "proc-macro")]
        for record in records:
            record["fresh"] = record["target"]["name"] not in names
        records.append({"reason": "build-finished", "success": True})
        self.assertEqual(verify.check_artifacts(records, rebuild=True), (7, 1))
        with self.assertRaisesRegex(ValueError, "reused"):
            verify.check_artifacts(records)
        for record in records[:-1]:
            name = record["target"]["name"]
            if name in names:
                with self.subTest(name=name), self.assertRaisesRegex(ValueError, "missing kernel"):
                    record["fresh"] = True
                    verify.check_artifacts(records, rebuild=True)
                record["fresh"] = False

    def test_image_identity_and_size(self):
        image = bytearray(64) + b"megrez-native-123456789"
        image[48:60] = b"RISCV\0\0\0RSC\x05"
        struct.pack_into("<QQ", image, 8, 0x200000, len(image))
        revision = "123456789" + "0" * 31
        self.assertEqual(verify.check_image(image, revision), "megrez-native-123456789")
        for invalid in (image[:-1], image[1:], bytes(len(image))):
            with self.assertRaises(ValueError):
                verify.check_image(invalid, revision)
        with self.assertRaisesRegex(ValueError, "marker"):
            verify.check_image(image, "a" * 40)
