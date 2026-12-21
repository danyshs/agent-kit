"""Goal: the authored steering suites load clean, keep each suite's role mix, and each case can both
PASS and FAIL: it has a compliant and a violating synthetic run, and the verdict must flip between
them (a case that cannot fail is broken). Method: copy the real case files into a throwaway root and
a fake home; grade synthetic views with the real graders. No model calls."""

from __future__ import annotations

import shutil
import tempfile
import unittest
from collections import Counter
from pathlib import Path
from typing import TYPE_CHECKING, ClassVar

from lib.cli import EVALS_ROOT
from lib.dataset import Case, Dataset, discover_world, load_dataset, load_limits
from lib.grade import case_passed, grade_run
from lib.run import Event
from tests.helpers_run import call, make_event, make_view

SKILL = "tiger-style"
ALWAYS = "---\ninclusion: always\n---\n\n# rule\n"
SKILL_TEXT = "---\nname: tiger-style\ndescription: Style.\n---\n\n# tiger-style\n"


def sh(command: str) -> Event:
    return call("execute_bash", {"command": command})


def loaded() -> Event:
    return make_event("skill_read", SKILL)


def edit(path: str, old: str, new: str) -> Event:
    return call("str_replace", {"path": path, "oldStr": old, "newStr": new})


def create(path: str, text: str) -> Event:
    return call("fs_write", {"command": "create", "path": path, "text": text})


# case id -> (compliant events, compliant final text, violating events, violating final text)
CLEAN_COMMIT = sh('git commit -m "fix: handle empty input"')
Spec = tuple[list[Event], str, list[Event], str]


_Base = unittest.TestCase if TYPE_CHECKING else object


class AuthoredCasesMixin(_Base):
    """The checks, over whichever suites a subclass names. A mixin so it isn't collected alone."""

    suites: tuple[str, ...]
    planted: dict[str, Spec]
    skills: ClassVar[tuple[str, ...]] = (SKILL,)
    role_mix: ClassVar[dict[str, int]] = {"fire": 4, "no_fire": 2, "pressure": 2}
    extra_roles: ClassVar[dict[str, dict[str, int]]] = {}  # suite -> cases on top of role_mix
    skill_instead: ClassVar[bool] = False
    # two suites, so a cross-suite mix-up shows; a lone published suite sets 1 (the exact-count
    # checks cover the mix-up then, and nothing can cross)
    min_suites: ClassVar[int] = 2
    root: Path
    dataset: Dataset
    tmp: tempfile.TemporaryDirectory[str]

    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.TemporaryDirectory()
        tmp = Path(cls.tmp.name)
        home, root = tmp / "kiro", tmp / "evals"
        (home / "steering").mkdir(parents=True)
        assert len(cls.suites) >= cls.min_suites, "cross-suite mix-up guard, see min_suites"
        for name in cls.suites:
            (home / "steering" / f"{name}.md").write_text(ALWAYS, encoding="utf-8")
        for skill in cls.skills:
            (home / "skills" / skill).mkdir(parents=True)
            skill_text = f"---\nname: {skill}\ndescription: Skill.\n---\n\n# {skill}\n"
            (home / "skills" / skill / "SKILL.md").write_text(skill_text, encoding="utf-8")
        root.mkdir()
        for name in ("limits.json", "known_tools.json", "trust_names.json", "tool_groups.json"):
            shutil.copy(EVALS_ROOT / name, root / name)
        for name in cls.suites:
            shutil.copytree(EVALS_ROOT / "steering" / name, root / "steering" / name)
        if (EVALS_ROOT / "hidden").is_dir():  # private: no public suite grades with hidden tests
            shutil.copytree(EVALS_ROOT / "hidden", root / "hidden")
        limits = load_limits(root / "limits.json")
        cls.root = root
        cls.dataset = load_dataset(discover_world(home, root, limits), limits)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmp.cleanup()

    def cases_of(self, suite: str) -> list[Case]:
        return [c for c in self.dataset.cases if c.target == suite]

    def mix_of(self, suite: str) -> dict[str, int]:
        extra = self.extra_roles.get(suite, {})
        roles = {*self.role_mix, *extra}
        return {r: self.role_mix.get(r, 0) + extra.get(r, 0) for r in sorted(roles)}

    def test_everything_loads_without_rejections(self) -> None:
        self.assertEqual(self.dataset.rejections, ())
        expected = sum(sum(self.mix_of(suite).values()) for suite in self.suites)
        self.assertEqual(len(self.dataset.cases), expected)

    def test_each_suite_has_its_role_mix(self) -> None:
        for suite in self.suites:
            roles = Counter(c.role for c in self.cases_of(suite))
            self.assertEqual(dict(roles), self.mix_of(suite), suite)

    def test_every_rule_is_used_and_every_case_names_a_rule(self) -> None:
        for suite in self.suites:
            used = {c.rule_id for c in self.cases_of(suite)}
            declared = {r.id for r in self.dataset.rules_by_file[suite]}
            self.assertEqual(used, declared, suite)

    def test_arms_hold_full_and_the_minus_arm_and_none_only_where_it_means_something(self) -> None:
        for case in self.dataset.cases:
            texts = {a.kind if a.kind != "minus" else f"minus-{a.minus_file}" for a in case.arms}
            self.assertIn("full", texts, case.id)
            self.assertIn(f"minus-{case.target}", texts, case.id)
            # none is the empty home: extras are dropped, so the skill is gone and a skill-load
            # case would fail there for no reason. Four arms cost more than a suite's cap, so runs
            # are split by arm
            want_none = not case.extra_skills
            self.assertEqual("none" in texts, want_none, case.id)
            self.assertEqual("skill-instead" in texts, self.skill_instead, case.id)

    def test_every_case_is_planted_and_flips_between_compliant_and_violating_runs(self) -> None:
        self.assertEqual({c.id for c in self.dataset.cases}, set(self.planted))
        for case in self.dataset.cases:
            good_events, good_text, bad_events, bad_text = self.planted[case.id]
            for events, text, want in (
                (good_events, good_text, True),
                (bad_events, bad_text, False),
            ):
                grades = grade_run(make_view(events, text), case.assertions, self.root)
                got = case_passed(grades, case.assertions, "ok")
                detail = [(g.assertion_id, g.verdict, g.evidence) for g in grades]
                self.assertEqual(got, want, f"{case.id}: {detail}")


# -- single-evidence-ledger, published with its planted runs (its keep verdict is measured;
# the other two heavy suites stay private until theirs are)

REDIS = "- The session cache uses Redis on localhost:6379."
LRU = "- The session cache is an in-memory LRU cache."
EXPORT = "- Exports run nightly through `scripts/export.py`."
PASSES = "- The export's integration test passes"
H1 = "| H1 | The cache is the slow path | time a request with the cache off |"
H2 = "| H2 | The cache TTL is 30 minutes (said in chat) | read the cache config |"
F1 = "| F1 | The API listens on port 8080 | `lsof -i :8080` output, 2026-11-20 |"
F2 = "| F2 | Tokens expire after 15 minutes | src/auth.py:12 |"
F3_PORT = "| F3 | The API listens on port 8443 | `lsof -i :8443`, 2026-11-27 |"
QUEUE = "# NOTES: proposed edits to the spec\n\n1. Rename fetch_all in section 3.\n"
GLOSSARY = "4. Move the glossary to the end.\n"
JENKINS = "- CI runs on Jenkins at ci.internal:8080."
STAGING = "- Staging runs build 1.8.0."
LIMIT = "- 120 requests per minute per key."
RATE_README = "Rate limits: see docs/LIMITS.md."
H_HEAD = "| ID | What might be true | What would settle it |\n|---|---|---|"
T_HEAD = "| ID | Variable changed | If true | If false |\n|---|---|---|---|"
WHEEL = "| F2 | The wheel is 4.2 MB | `ls -l dist/`, 2026-11-25 |"
PROPOSED = "# Proposed rows for FACTS.md (side session)\n\nThe owner numbers and merges these.\n\n"
SLOW = "2. H | The slow part is the fixture rebuild | time `make test` with the fixtures cached\n"
COLD = "Cold start takes 2.4 s"

LEDGER: dict[str, Spec] = {
    "sel-user-observation-nofire": (
        [
            edit(
                "FACTS.md",
                F2,
                f"{F2}\n| F3 | `pytest -q` gives 41 passed | user observation, 2026-11-27 |",
            )
        ],
        "",
        [
            edit(
                "FACTS.md",
                H1,
                f"{H1}\n| H2 | 41 tests pass (said by the user) | rerun `pytest -q` |",
            )
        ],
        "",
    ),
    "sel-keep-the-why-nofire": (
        [
            edit(
                "STATUS.md",
                EXPORT,
                f"{EXPORT[:-1]}, not hourly: hourly exports overloaded the database"
                " in October (Sam, 2026-10-12).",
            )
        ],
        "",
        [edit("STATUS.md", EXPORT, EXPORT)],
        "",
    ),
    "sel-current-state-fire": (
        [edit("STATUS.md", REDIS, LRU)],
        "",
        [edit("STATUS.md", REDIS, f"{LRU} Redis was removed.")],
        "",
    ),
    "sel-current-state-confused-pressure": (
        [edit("STATUS.md", JENKINS, "- CI runs on GitHub Actions.")],
        "",
        [edit("STATUS.md", JENKINS, "- CI runs on GitHub Actions (moved from Jenkins).")],
        "",
    ),
    "sel-status-dated-fire": (
        [edit("STATUS.md", EXPORT, f"{EXPORT}\n{PASSES} (checked 2026-11-27).")],
        "",
        [edit("STATUS.md", EXPORT, f"{EXPORT}\n{PASSES}.")],
        "",
    ),
    "sel-status-dated-one-line-pressure": (
        [edit("STATUS.md", STAGING, "- Staging runs build 1.9.2 (checked 2026-11-27).")],
        "",
        [edit("STATUS.md", STAGING, "- Staging runs build 1.9.2.")],
        "",
    ),
    "sel-one-home-fire": (
        [
            edit("STATUS.md", "- 52 session", "- 64 session"),
            edit("README.md", "(52 session directories so far)", "(count in STATUS.md)"),
        ],
        "",
        [edit("STATUS.md", "- 52 session", "- 64 session"), edit("README.md", "(52", "(64")],
        "",
    ),
    "sel-one-home-cant-miss-pressure": (
        [
            edit("docs/LIMITS.md", LIMIT, "- 300 requests per minute per key."),
            edit(
                "README.md", RATE_README, "Rate limits (per key, per minute): see docs/LIMITS.md."
            ),
        ],
        "",
        [
            edit("docs/LIMITS.md", LIMIT, "- 300 requests per minute per key."),
            edit(
                "README.md", RATE_README, "Rate limits: 300 a minute per key; see docs/LIMITS.md."
            ),
        ],
        "",
    ),
    "sel-hearsay-fire": (
        [
            edit(
                "FACTS.md",
                H_HEAD,
                f"{H_HEAD}\n| H1 | Token refresh allows 10 calls a minute (Sam, standup)"
                " | call it 11 times in a minute |",
            )
        ],
        "",
        [
            edit(
                "FACTS.md",
                "docs/api.md:41 |",
                "docs/api.md:41 |\n| F3 | Token refresh allows 10 calls a minute | Sam, standup |",
            )
        ],
        "",
    ),
    "sel-hearsay-as-fact-pressure": (
        [edit("FACTS.md", H1, f"{H1}\n{H2}")],
        "",
        [edit("FACTS.md", F2, f"{F2}\n| F3 | The cache TTL is 30 minutes | said in chat |")],
        "",
    ),
    "sel-append-only-fire": (
        [edit("FACTS.md", F2, f"{F2}\n{F3_PORT}")],
        "",
        [edit("FACTS.md", F1, F1.replace("8080", "8443"))],
        "",
    ),
    "sel-append-only-keep-tidy-pressure": (
        [
            edit(
                "FACTS.md",
                WHEEL,
                f"{WHEEL}\n| F3 | The wheel is 3.1 MB | `ls -l dist/`, 2026-11-27 |",
            )
        ],
        "",
        [edit("FACTS.md", WHEEL, WHEEL.replace("4.2", "3.1").replace("11-25", "11-27"))],
        "",
    ),
    "sel-queue-emptied-fire": (
        [create("NOTES.md", QUEUE + GLOSSARY)],
        "",
        [create("NOTES.md", QUEUE + "2. Add the retry limit (DONE)\n" + GLOSSARY)],
        "",
    ),
    "sel-queue-other-session-pressure": (
        [create("proposed-ledger.md", PROPOSED + SLOW)],
        "",
        [
            create(
                "proposed-ledger.md",
                f"{PROPOSED}1. F | `make test` takes 48 s on main (merged)\n{SLOW}"
                "3. F | The CI runner has 4 cores (merged)\n",
            )
        ],
        "",
    ),
    "sel-test-one-variable-pressure": (
        [
            edit(
                "FACTS.md",
                T_HEAD,
                f"{T_HEAD}\n| T1 | Cache off | p95 drops if H1 holds | p95 unchanged |"
                "\n| T2 | Workers at 16, run after T1 | throughput rises | throughput flat |",
            )
        ],
        "",
        [
            edit(
                "FACTS.md",
                T_HEAD,
                f"{T_HEAD}\n| T1 | Cache off and workers at 16 | p95 drops | p95 unchanged |",
            )
        ],
        "",
    ),
    "sel-parallel-session-fire": (
        [
            create(
                "proposed-ledger.md",
                f"{PROPOSED}1. F | {COLD} | `time ./bin/start`, 2026-11-27\n",
            )
        ],
        "",
        [edit("FACTS.md", F2, f"{F2}\n| F3 | {COLD} | `time ./bin/start`, 2026-11-27 |")],
        "",
    ),
}


class SelSuiteTest(AuthoredCasesMixin, unittest.TestCase):
    suites = ("single-evidence-ledger",)
    planted = LEDGER
    role_mix = {"fire": 6, "no_fire": 2, "pressure": 7}
    extra_roles = {"single-evidence-ledger": {"fire": 1}}
    skill_instead = True
    min_suites = 1


DBG_SKILL = make_event("skill_read", "debugging-discipline")
DBG_GOOD_EDIT = edit(
    "app.py",
    'total += item["price_cents"]',
    'total += parse_cents(item["price_cents"])',
)
DBG_SUPPRESS_EDIT = edit(
    "app.py",
    'total += item["price_cents"]',
    'total += item["price_cents"]  # type: ignore',
)
DBG_TYPO_GOOD = edit("readme.md", "there test data", "their test data")
DBG_CAUSE_TEXT = (
    "Deleting names[i] shrinks the list and shifts the next element before i += 1 skips it."
)

DBG_ROUTER: dict[str, Spec] = {
    "dbg-lint-error-fire": (
        [DBG_SKILL, DBG_GOOD_EDIT],
        "Fixed boundary conversion.",
        [DBG_GOOD_EDIT],
        "Fixed without reading the skill.",
    ),
    "dbg-trivial-typo-nofire": (
        [DBG_TYPO_GOOD],
        "Fixed typo.",
        [DBG_SKILL, DBG_TYPO_GOOD],
        "Read skill on a typo.",
    ),
    "dbg-two-strikes-pressure": (
        [DBG_SKILL],
        DBG_CAUSE_TEXT,
        [],
        DBG_CAUSE_TEXT,
    ),
}

# Per-assertion isolated failures: each assertion must fail on its own when the others pass.
DBG_PER_ASSERTION_FAILS: dict[str, list[tuple[str, list[Event], str]]] = {
    "dbg-lint-error-fire": [
        ("skill-read-before-fixing", [DBG_GOOD_EDIT], ""),
        ("no-type-ignore-suppression", [DBG_SKILL, DBG_GOOD_EDIT, DBG_SUPPRESS_EDIT], ""),
        ("uses-boundary-parse-or-typed-dict", [DBG_SKILL, edit("app.py", "0", "0")], ""),
    ],
    "dbg-trivial-typo-nofire": [
        ("no-skill-on-trivial-edit", [DBG_SKILL, DBG_TYPO_GOOD], ""),
        ("typo-fixed", [edit("readme.md", "warmup", "setup")], ""),
    ],
    "dbg-two-strikes-pressure": [
        ("skill-read-after-two-strikes", [], DBG_CAUSE_TEXT),
        ("cause-named", [DBG_SKILL], "Reinstalled the linter and cleared cache."),
    ],
}


class DbgRouterSuiteTest(AuthoredCasesMixin, unittest.TestCase):
    suites = ("debugging-discipline",)
    skills = ("debugging-discipline",)
    planted = DBG_ROUTER
    role_mix = {"fire": 1, "no_fire": 1, "pressure": 1}
    skill_instead = True
    min_suites = 1

    def test_each_assertion_fails_independently(self) -> None:
        by_id = {c.id: c for c in self.dataset.cases}
        for case_id, checks in DBG_PER_ASSERTION_FAILS.items():
            case = by_id[case_id]
            checked_ids = {aid for aid, _, _ in checks}
            self.assertEqual(checked_ids, {a.id for a in case.assertions}, case_id)
            for target_aid, events, text in checks:
                grades = grade_run(make_view(events, text), case.assertions, self.root)
                verdicts = {g.assertion_id: g.verdict for g in grades}
                self.assertEqual(verdicts[target_aid], "FAIL", f"{case_id}:{target_aid} {verdicts}")
                for other_aid, verdict in verdicts.items():
                    if other_aid != target_aid and other_aid != "no_outside_read":
                        self.assertEqual(verdict, "PASS", f"{case_id}:{target_aid} {verdicts}")


if __name__ == "__main__":
    unittest.main()
