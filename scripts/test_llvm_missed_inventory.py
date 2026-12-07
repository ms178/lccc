#!/usr/bin/env python3
"""Offline adversarial contracts: no credentials/network needed."""

import csv
import io
import json
import hashlib
from pathlib import Path
import tempfile
from contextlib import redirect_stdout
import unittest
from unittest.mock import Mock, patch
from llvm_missed_inventory import (
    comments,
    enumerate_items,
    inventory_csv,
    classify,
    main,
    paginated_json,
)
from llvm_missed_triage import tier_for


def item(n, **extra):
    return dict(
        number=n,
        title=f"test {n}",
        state="closed",
        html_url=f"https://github.com/llvm/llvm-project/issues/{n}",
        updated_at="2026-10-20T00:00:00Z",
        labels=[{"name": "missed-optimization"}],
        comments=0,
        **extra,
    )


class InventoryTests(unittest.TestCase):
    def test_paginated_json_flattens_sequential_page_arrays(self):
        rows, pages = paginated_json(
            '[{"number":1},{"number":2}]\n[{"number":3}]\n'
        )
        self.assertEqual([row["number"] for row in rows], [1, 2, 3])
        self.assertEqual(pages, 2)

    def test_paginates_past_search_limit_and_keeps_prs(self):
        rows = [item(n) for n in range(1, 1202)]
        rows[-1]["pull_request"] = {"url": "pr"}
        get = Mock(return_value=rows)
        found = enumerate_items(get)
        self.assertEqual(len(found), 1201)
        self.assertEqual(get.call_count, 1)
        self.assertIn("per_page=100", get.call_args.args[0])
        self.assertTrue(get.call_args.kwargs["paginate"])
        csv_rows = list(csv.DictReader(io.StringIO(inventory_csv(found.values()))))
        self.assertEqual(csv_rows[-1]["kind"], "pr")
        self.assertEqual(csv_rows[0]["review_status"], "unreviewed")

    def test_exact_page_multiple_is_returned_by_paginated_request(self):
        get = Mock(return_value=[item(n) for n in range(100)])
        self.assertEqual(len(enumerate_items(get)), 100)
        self.assertEqual(get.call_count, 1)
        self.assertTrue(get.call_args.kwargs["paginate"])

    def test_empty_duplicate_wrong_label_and_error_fail_closed(self):
        for replies in (
            [[]],
            [[item(1), item(1)]],
            [[dict(item(1), labels=[])]],
            [{"message": "bad"}],
        ):
            with self.subTest(replies=replies), self.assertRaises(ValueError):
                enumerate_items(Mock(side_effect=replies))

    def test_csv_preserves_quoting_and_never_claims_verified(self):
        x = item(1)
        x["title"] = '  =danger("x"),\nnext'
        row = next(csv.DictReader(io.StringIO(inventory_csv([x]))))
        self.assertEqual(row["title"], "'" + x["title"])
        self.assertEqual(row["review_status"], "unreviewed")
        reviewed = next(
            csv.DictReader(io.StringIO(inventory_csv([x], {1: "covered-limited"})))
        )
        self.assertEqual(reviewed["review_status"], "covered-limited")

    def test_comments_paginate_and_reject_incomplete_or_duplicate(self):
        x = item(1)
        x["comments"] = 101
        get = Mock(return_value=[{"id": n} for n in range(101)])
        result = comments(get, x)
        self.assertEqual(len(result["comments"]), 101)
        self.assertTrue(get.call_args.kwargs["paginate"])
        gap = comments(Mock(return_value=[{"id": 1}]), x)
        self.assertEqual(gap["counter_gap"], 100)
        with self.assertRaises(ValueError):
            comments(Mock(return_value=[{"id": 1}, {"id": 1}]), x)

    def run_resume(self, folder, cases, corrupt=None):
        root = Path(folder)
        posts = json.dumps(item(1)) + "\n"
        conversations = (
            json.dumps({"number": 1, "comments": [], "counter_gap": 0}) + "\n"
        )
        manifest = {
            "posts_sha256": hashlib.sha256(posts.encode()).hexdigest(),
            "comments_sha256": hashlib.sha256(conversations.encode()).hexdigest(),
        }
        (root / "posts.jsonl").write_text(posts + (" " if corrupt == "posts" else ""))
        (root / "comments.jsonl").write_text(
            conversations + (" " if corrupt == "comments" else "")
        )
        (root / "manifest.json").write_text(json.dumps(manifest))
        (root / "ledger.json").write_text(json.dumps({"cases": cases}))
        argv = [
            "inventory",
            "--output",
            str(root),
            "--csv",
            str(root / "inventory.csv"),
            "--ledger",
            str(root / "ledger.json"),
            "--comments",
            "--resume",
        ]
        with patch("sys.argv", argv), patch(
            "llvm_missed_inventory.subprocess.run"
        ) as network, redirect_stdout(io.StringIO()):
            main()
            network.assert_not_called()
        return json.loads((root / "manifest.json").read_text())

    def test_hash_checked_resume_derives_coverage_without_network(self):
        with tempfile.TemporaryDirectory() as folder:
            manifest = self.run_resume(
                folder, [{"number": 1, "status": "covered-limited"}]
            )
            self.assertEqual(manifest["status"], "complete")
            self.assertEqual(manifest["requests_this_invocation"], 0)
            self.assertEqual(
                manifest["csv_sha256"],
                hashlib.sha256(
                    (Path(folder) / "inventory.csv").read_bytes()
                ).hexdigest(),
            )
            self.assertIn(
                "covered-limited", (Path(folder) / "inventory.csv").read_text()
            )

    def test_resume_rejects_tampered_snapshots(self):
        for corrupt in ("posts", "comments"):
            with self.subTest(
                corrupt=corrupt
            ), tempfile.TemporaryDirectory() as folder, self.assertRaisesRegex(
                ValueError, "hash mismatch"
            ):
                self.run_resume(folder, [], corrupt)

    def test_ledger_rejects_unknown_duplicate_and_overclaimed_status(self):
        for cases in (
            [{"number": 9, "status": "unreviewed"}],
            [{"number": 1, "status": "unreviewed"}] * 2,
            [{"number": 1, "status": "optimal"}],
        ):
            with self.subTest(
                cases=cases
            ), tempfile.TemporaryDirectory() as folder, self.assertRaises(ValueError):
                self.run_resume(folder, cases)

    def test_classifier_is_routing_not_validation(self):
        x = item(1)
        self.assertEqual(classify(x)[0], "unclassified-review")
        x["labels"] += [{"name": "lld:ELF"}]
        self.assertEqual(classify(x)[0], "linker-review")
        x["labels"] = [{"name": "backend:X86"}]
        self.assertEqual(classify(x)[0], "supported-target-review")
        x["labels"] = [{"name": "backend:AMDGPU"}]
        self.assertEqual(classify(x)[0], "unsupported-target-review")

    def test_triage_keeps_supported_backends_and_shared_ir_opportunities(self):
        cases = (
            (
                "[AArch64] shift lowering regression",
                "x86 is mentioned in the discussion",
                "aarch64-scalar-backend",
                True,
            ),
            (
                "[RISCV] improve integer shift lowering",
                "",
                "riscv-scalar-backend",
                True,
            ),
            (
                "C++ InstCombine missed bitwise fold",
                "",
                "middle-end-scalar",
                True,
            ),
            (
                "[MLIR] missed optimization in scalar fold",
                "",
                "middle-end-scalar",
                True,
            ),
            (
                "[AMDGPU] wavefront intrinsic lowering",
                "",
                "manual-check",
                False,
            ),
        )
        for title, body, expected_tier, expected_applicable in cases:
            with self.subTest(title=title):
                tier, applicable = tier_for({"title": title, "body": body})
                self.assertEqual(tier, expected_tier)
                self.assertEqual(applicable, expected_applicable)
        # A mention in the body does not override the report's x86 scope.
        tier, applicable = tier_for(
            {"title": "[x86] scalar shift lowering", "body": "also affects AMDGPU"}
        )
        self.assertEqual(tier, "x86-scalar-backend")
        self.assertTrue(applicable)

        # Language/framework labels by themselves are not unsupported-target
        # evidence. Applicability is determined from the title's target, not
        # the issue's C++ or MLIR labels.
        for label in ("C++", "MLIR"):
            with self.subTest(language_label=label):
                tier, applicable = tier_for(
                    {
                        "title": "Missed optimization in a scalar fold",
                        "body": "",
                        "labels": [{"name": label}],
                    }
                )
                self.assertEqual(tier, "middle-end-scalar")
                self.assertTrue(applicable)

        # Keep exclusion matching robust to LLVM's glued target/pass names and
        # common ABI suffixes. These are unsupported-target reports, unlike a
        # title that explicitly compares an unsupported target with RISC-V.
        for title in (
            "AMDGPURewriteAGPRCopyMFMA should handle ds_write2 instructions",
            "MipsR6: fcmp+select for FP64 emits needless moves",
            "PowerPC64LE codegen misses a folding opportunity",
        ):
            with self.subTest(unsupported_title=title):
                self.assertFalse(tier_for({"title": title, "body": ""})[1])
        tier, applicable = tier_for(
            {"title": "[RISC-V] codegen compared with MIPS", "body": ""}
        )
        self.assertEqual(tier, "riscv-scalar-backend")
        self.assertTrue(applicable)
        self.assertEqual(
            tier_for({"title": "RV64IMAFDC missed optimization", "body": ""})[0],
            "riscv-scalar-backend",
        )

    def test_triage_keyword_boundaries_avoid_substring_false_positives(self):
        for title in (
            "Missed optimization for a generic scalar expression",
            "Intrinsic lowering opportunity",
            "[clang] div/ldiv/lldiv should be recognized as builtin",
        ):
            with self.subTest(title=title):
                self.assertEqual(
                    tier_for({"title": title, "body": ""})[0], "manual-check"
                )
        self.assertEqual(
            tier_for({"title": "SSE2 missed optimization", "body": ""})[0],
            "x86-scalar-backend",
        )
        self.assertEqual(
            tier_for({"title": "AVX512BW missed optimization", "body": ""})[0],
            "x86-scalar-backend",
        )
        self.assertEqual(
            tier_for(
                {"title": "MergeICmps does not work for non-eq comparisons", "body": ""}
            )[0],
            "middle-end-scalar",
        )


if __name__ == "__main__":
    unittest.main()
