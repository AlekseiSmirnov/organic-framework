"""Unit tests for bin/of_model.py, bin/of_measures.py and bin/of_studio.py. Pure logic: fixtures only.

Run: python3 -m unittest discover -s tests
"""

import os
import re
import sys
import time
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "bin"))

import of_diagnose  # noqa: E402
import of_measures as M  # noqa: E402
import of_model  # noqa: E402
import of_studio  # noqa: E402

FA, Q0 = M.FA, M.QV0
of_measures_FA = M.FA

DOC = {
    "organization": "acme",
    "systems": {
        "trading": {"kind": "target"},
        "bot": {"kind": "target", "parent": "trading", "keeper": "bot_operator", "repos": ["arb"],
                "paths": ["arb/crates/bot/**"], "depends_on": [{"system": "k8s", "kind": "enabled_by"}]},
        "k8s": {"kind": "enabling", "keeper": "k8s_keeper", "repos": ["infra"]},
        "data": {"kind": "enabling", "keeper": "data_keeper"},
    },
    "positions": [
        {"name": "bot_operator", "system": "bot", "role": "operator", "kind": "keeper", "owner": "founder",
         "throughput": "sustain", "holder": {"session": "s-op"}},
        {"name": "bot_search", "system": "bot", "role": "search", "kind": "project", "owner": "bot_operator",
         "throughput": "raise", "holder": {"session": "s-search"}, "waiting_on": "owner"},
        {"name": "k8s_keeper", "system": "k8s", "role": "keeper", "kind": "keeper", "owner": "colleague",
         "throughput": "expense", "holder": {"session": "s-k8s"}},
        {"name": "colleague", "system": "k8s", "role": "owner", "kind": "owner", "owner": "founder",
         "holder": {"runtime": "human"}},
        {"name": "data_keeper", "system": "data", "role": "keeper", "kind": "keeper", "owner": "founder",
         "status": "parked"},
    ],
}


def ev(i, ts, name, sid, payload=None, position=None, cwd="~/acme", source="hook"):
    return {"event_id": f"e{i}", "ts": ts, "name": name, "session_id": sid, "position": position,
            "payload": payload or {}, "cwd": cwd, "source": source}


def prompt(i, ts, sid, text, kind="founder", cats=(), approval=None, reply_to=None, **kw):
    pl = {"origin": "human", "text": text, "classifications": {FA: {"kind": kind, "cats": list(cats), "approval": approval}}}
    if reply_to:
        pl["reply_to"] = reply_to
    return ev(i, ts, "of.human_prompt", sid, pl, **kw)


def question(i, ts, sid, q0=True):
    return ev(i, ts, "of.agent_question", sid, {"detected_by": "heuristic", "classifications": {Q0: q0, "q-v1": True},
                                                "questions": [{"question": "merge?"}]})


def judged(rows):
    """The judge's verdict after every heuristic question (bin/of_judge.py, founder's ask ddd6e3a3): a guessed question
    is a candidate shown to nobody until the judge confirms that the agent waits on its owner."""
    out = []
    for r in rows:
        out.append(r)
        if r["name"] == "of.agent_question" and r["payload"].get("detected_by") == "heuristic":
            out.append({"event_id": "j" + r["event_id"], "ts": r["ts"], "name": "of.agent_question_judged",
                        "session_id": r["session_id"], "position": r["position"], "cwd": r["cwd"], "source": "of",
                        "payload": {"ask_id": r["event_id"], "verdict": "owner_question",
                                    "question": r["payload"]["questions"][0]["question"]}})
    return out


class ModelTest(unittest.TestCase):
    def test_owner_chain_and_units(self):
        m = of_model.build(DOC, [], at="2026-11-05T00:00Z")
        p = m["positions"]
        self.assertEqual(p["bot_search"]["accountable"], "founder")      # via bot_operator, an agent
        self.assertEqual(p["k8s_keeper"]["accountable"], "colleague")    # a human owner below the founder
        self.assertEqual(p["colleague"]["accountable"], "founder")
        self.assertEqual(m["units"]["colleague"], ["k8s_keeper"])

    def test_coverage_flags(self):
        m = of_model.build(DOC, [], at="2026-11-05T00:00Z")
        cov = m["coverage"]["systems"]
        self.assertEqual(cov["trading"]["flags"], [])   # a supersystem whose every part has a keeper
        self.assertNotIn("orphan", cov["trading"]["flags"])      # a supersystem of bot
        doc = dict(DOC, systems=dict(DOC["systems"], web={"kind": "target", "parent": "trading"}))
        self.assertIn("no_keeper", of_model.build(doc, [], at="2026-11-05T00:00Z")["coverage"]["systems"]["trading"]["flags"])
        doc = dict(DOC, systems=dict(DOC["systems"], old={"kind": "target", "lifecycle": "unsupported", "repos": ["old"]},
                                     dana={"kind": "target", "governed_by": "external:dana"}))
        wr = [ev(i, "2026-11-04T10:00Z", "of.work_record", None, {"repo": "old", "systems": ["old"], "position": p})
              for i, p in ((1, "bot_search"), (2, "k8s_keeper"))]
        m = of_model.build(doc, wr, at="2026-11-05T00:00Z")
        self.assertEqual(m["coverage"]["systems"]["old"]["writers"], {"bot_search": 1, "k8s_keeper": 1})   # shown
        self.assertEqual((m["systems"]["old"]["lifecycle"], m["systems"]["bot"]["lifecycle"]), ("unsupported", "live"))
        cov = m["coverage"]["systems"]
        self.assertEqual((cov["old"]["flags"], cov["old"]["notes"]), ([], []))   # shown, not flagged
        self.assertEqual((cov["dana"]["flags"], cov["dana"]["notes"]), (["orphan"], ["kept by dana (external)"]))
        self.assertIn("keeper_parked", cov["data"]["flags"])
        self.assertEqual(cov["bot"]["homes"], ["bot_search"])
        self.assertEqual(cov["bot"]["flags"], [])

    def test_declared_dsm_and_logical_coupling(self):
        wr = [ev(1, "2026-11-04T10:00Z", "of.work_record", "s-search",
                 {"repo": "org/arb", "paths": ["crates/bot/src/a.rs"], "touched": [{"repo": "infra", "path": "k/x.yaml"}]}),
              ev(2, "2026-11-04T11:00Z", "of.work_record", "s-op", {"repo": "arb", "paths": ["crates/bot/b.rs"]})]
        m = of_model.build(DOC, wr, at="2026-11-05T00:00Z")
        self.assertEqual(m["system_dsm"][("bot", "k8s")]["declared"], "enabled_by")
        self.assertEqual(m["system_dsm"][("bot", "k8s")]["coupling"], 1)
        cov = m["coverage"]["systems"]["bot"]
        self.assertEqual(cov["writers"], {"bot_search": 1, "bot_operator": 1})
        self.assertIn("fragmented", cov["flags"])
        self.assertIn("non_keeper_writes", cov["flags"])
        self.assertEqual(of_model.cell_code(m["dmm"][("bot_search", "bot")]), "W1h")

    def test_imported_systems_are_used_as_given(self):
        wr = [ev(1, "2026-11-04T10:00Z", "of.work_record", "s-op", {"repo": "org/x", "systems": ["bot", "k8s", "gone"]}),
              ev(2, "2026-11-04T10:00Z", "of.work_record", "s-op", {"repo": "org/x", "systems": []})]
        m = of_model.build(DOC, wr, at="2026-11-05T00:00Z")
        self.assertEqual(m["system_dsm"][("bot", "k8s")]["coupling"], 1)
        self.assertEqual(m["coverage"]["systems"]["k8s"]["writers"], {"bot_operator": 1})
        self.assertEqual(m["unmapped_work_records"], 1)

    def test_work_on_a_system_that_is_not_live_is_not_orphan_work(self):
        doc = dict(DOC, systems=dict(DOC["systems"], old={"kind": "target", "lifecycle": "unsupported"},
                                     lonely={"kind": "target"}))
        chk = lambda i, sysid, verdict, ver: ev(i, "2026-11-04T10:00Z", "of.mandate_check", "s-op",
                                                {"verdict": verdict, "system": sysid, "router_version": ver, "tool_name": "Edit"})
        rows = [chk(1, "old", "unowned", "rt-v4"), chk(2, "old", "non_live:unsupported", "rt-v5"), chk(3, "lonely", "unowned", "rt-v5")]
        m = of_model.build(doc, rows, at="2026-11-05T00:00Z")
        self.assertEqual(set(m["orphan_work"]), {"lonely"})
        self.assertEqual((m["mandate"]["bot_operator"]["non_live"], m["mandate"]["bot_operator"]["unowned"]), (2, 1))

    def test_a_commit_without_systems_maps_by_its_paths(self):
        """of import git leaves systems [] while the map names no paths; the model maps the paths with the map at t."""
        c = ev(1, "2026-11-04T10:00Z", "of.work_record", None,
               {"source": "git", "unit": "commit", "repo": "arb", "sha": "abc", "position": "bot_search",
                "paths": ["crates/bot/src/a.rs"], "systems": []})
        m = of_model.build(DOC, [c], at="2026-11-05T00:00Z")
        self.assertEqual(m["coverage"]["systems"]["bot"]["writers"], {"bot_search": 1})
        self.assertEqual(m["unmapped_work_records"], 0)

    def test_pr_links_attribute_merged_prs(self):
        gh = ev(1, "2026-11-04T10:00Z", "of.work_record", None,
                {"source": "gh", "repo": "Org/arb", "number": 12, "author": "founder-gh", "systems": ["bot"]})
        link = ev(2, "2026-11-03T10:00Z", "of.work_record", "old-session",
                  {"source": "pr-link", "repo": "Org/arb", "number": 12, "url": "https://github.com/Org/arb/pull/12"})
        seen = ev(3, "2026-11-03T09:00Z", "of.human_prompt", "old-session", {}, position="bot_search")
        orphan_link = ev(4, "2026-11-03T10:00Z", "of.work_record", "old-session", {"source": "pr-link", "repo": "Org/x", "number": 9})
        m = of_model.build(DOC, [gh, link, seen, orphan_link], at="2026-11-05T00:00Z")
        self.assertEqual(m["work_records"]["total"], 1)          # pr-links are not work records
        self.assertEqual(m["work_records"]["attributed"], 1)
        self.assertEqual(m["work_records"]["unmapped"], 0)
        self.assertEqual(m["coverage"]["systems"]["bot"]["writers"], {"bot_search": 1})

    def test_bot_authors_carry_no_coupling(self):
        wr = [ev(1, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "app/mergify", "systems": ["bot", "k8s"]}),
              ev(2, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "dependabot[bot]", "systems": ["bot", "k8s"]}),
              ev(3, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "founder-gh", "systems": ["bot", "k8s"]})]
        m = of_model.build(DOC, wr, at="2026-11-05T00:00Z")
        self.assertEqual(m["system_dsm"][("bot", "k8s")]["coupling"], 1)
        self.assertEqual(m["bot_work_records"], 2)

    def test_mandate_checks(self):
        mc = lambda i, v, sysid, tool="Edit", path=None: ev(i, "2026-11-04T10:00Z", "of.mandate_check", "s-search",
                                                            {"verdict": v, "system": sysid, "tool_name": tool, "path": path,
                                                             "router_version": "rt-v4"})
        rows = [mc(1, "in_mandate", "bot"), mc(2, "owned_by:k8s_keeper", "k8s", "Read"), mc(3, "owned_by:k8s_keeper", "k8s"),
                mc(4, "unowned", None, "Read", "~/acme/scratch/x.py"), mc(5, "unowned", "trading")]
        m = of_model.build(DOC, rows, at="2026-11-05T00:00Z")
        c = m["mandate"]["bot_search"]
        self.assertEqual((c["in_mandate"], c["owned_by"], c["unowned"], c["reads"], c["edits"]), (1, {"k8s_keeper": 2}, 2, 2, 3))
        self.assertEqual(m["orphan_work"], {"~/acme/scratch": {"bot_search": 1}, "trading": {"bot_search": 1}})
        self.assertIn("orphan_work", m["coverage"]["systems"]["trading"]["flags"])
        self.assertEqual(of_model.cell_code(m["dmm"][("bot_search", "k8s")]), "mr")
        self.assertEqual(m["position_dsm"][("bot_search", "k8s_keeper")]["reads"], 1)
        self.assertNotIn("scratch", of_model.snapshot(m))

    def test_wide_prs_and_runtime_basis(self):
        doc = {"systems": {"a": {"depends_on": [{"system": "b", "kind": "uses", "observed_by": "runtime"}]},
                           "b": {}, "c": {}, "d": {}, "e": {}}, "positions": []}
        wr = [ev(1, "2026-11-04T10:00Z", "of.work_record", None, {"author": "founder-gh", "systems": ["c", "d"]}),
              ev(2, "2026-11-04T10:00Z", "of.work_record", None, {"author": "founder-gh", "systems": ["c", "d", "e", "a"]})]
        m = of_model.build(doc, wr, at="2026-11-05T00:00Z")
        rows = {(r["a"], r["b"]): r for r in of_model.overlay(m)}
        self.assertEqual(rows[("a", "b")]["status"], "runtime_only")
        self.assertEqual((rows[("c", "d")]["coupling"], rows[("c", "d")]["wide"], rows[("c", "d")]["weighted"]), (1, 1, 1.33))
        self.assertEqual(rows[("c", "e")]["status"], "wide_only")      # only a 4-system PR touched both
        self.assertEqual({(r["a"], r["b"]): r for r in of_model.overlay(m, 4)}[("c", "e")]["status"], "undeclared")

    def test_mandate_checks_before_the_router_fix_are_discounted(self):
        mc = lambda i, ts, v, extra=None: ev(i, ts, "of.mandate_check", "s-search",
                                             dict({"verdict": v, "system": None, "tool_name": "Bash", "path": "~/acme"}, **(extra or {})))
        v2 = {"router_version": "rt-v2"}
        rows = [mc(1, "2026-11-04T08:00Z", "unowned"),                              # rt-v1: ignored
                mc(2, "2026-11-04T09:00Z", "unscoped", v2), mc(3, "2026-11-04T09:10Z", "unowned", v2),
                mc(4, "2026-11-03T09:00Z", "unowned", {"router_version": "rt-v3"})]
        built = of_model.build(DOC, rows, at="2026-11-05T00:00Z")
        c = built["mandate"]["bot_search"]
        self.assertEqual((c["unowned"], c["unscoped"]), (2, 1))
        self.assertEqual(built["orphan_work"], {})   # an orphan area needs rt-v4: earlier routers misjudged linked worktrees
        # before rt-v7 the router judged a path under a root that is itself a repository unowned: the map's repositories
        rv = lambda v: {"router_version": f"rt-v{v}"}
        home = os.path.expanduser("~")
        rows = [ev(5, "2026-11-04T10:00Z", "of.mandate_check", "s-search", dict({"verdict": "unowned", "tool_name": "Edit",
                                                                                  "path": path}, **rv(v)))
                for path, v in (("~/arb/notes/x.md", 6), (home + "/arb/notes/y.md", 6), ("~/arb/notes/z.md", 7),
                                ("~/acme/scratch/x.py", 6))]
        built = of_model.build(DOC, rows, at="2026-11-05T00:00Z")
        self.assertEqual(built["map_repos"], ["arb", "infra"])
        self.assertEqual(built["orphan_work"], {"~/arb/notes": {"bot_search": 1}, "~/acme/scratch": {"bot_search": 1}})

    def test_overlay_statuses(self):
        wr = [ev(1, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "founder-gh", "systems": ["bot", "k8s"]}),
              ev(2, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "founder-gh", "systems": ["bot", "data"]}),
              ev(3, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "founder-gh", "systems": ["data", "bot"]})]
        rows = {(r["a"], r["b"]): r for r in of_model.overlay(of_model.build(DOC, wr, at="2026-11-05T00:00Z"))}
        self.assertEqual((rows[("bot", "k8s")]["status"], rows[("bot", "k8s")]["ab"]), ("both", "enabled_by"))
        self.assertEqual((rows[("bot", "data")]["status"], rows[("bot", "data")]["coupling"]), ("undeclared", 2))

    def test_events_after_t_do_not_count(self):
        wr = [ev(1, "2026-11-06T10:00Z", "of.work_record", "s-op", {"repo": "arb", "paths": ["crates/bot/b.rs"]})]
        m = of_model.build(DOC, wr, at="2026-11-05T00:00Z")
        self.assertEqual(m["coverage"]["systems"]["bot"]["writers"], {})

    def test_position_dsm_decays(self):
        rows = [question(1, "2026-11-02T00:00Z", "s-search"), question(2, "2026-11-05T00:00Z", "s-search")]
        m = of_model.build(DOC, rows, at="2026-11-05T00:00Z")
        e = m["position_dsm"][("bot_search", "founder")]
        self.assertEqual(e["asks"], 2)
        self.assertAlmostEqual(e["weight"], 1.5, places=3)   # 1 + 2^(-72/72)

    def test_path_map_prefers_globs(self):
        pm = of_model.PathMap(DOC["systems"])
        self.assertEqual(pm.system("arb", "crates/bot/x.rs"), "bot")
        self.assertIsNone(pm.system("arb", "README.md"))      # the repo is only claimed by paths
        self.assertEqual(pm.system("infra", "any/file"), "k8s")
        self.assertEqual(pm.repo_names(), {"arb", "infra"})

    def test_a_negated_glob_class_matches_what_it_says(self):
        # a user organization, 2026-11-12: [!x] was read as a regex class, matching only "!" and "x" (as bin/of's)
        for pat in ("src/[!t]*.py", "src/[^t]*.py"):
            rx = of_model.glob_regex(pat)
            self.assertTrue(rx.match("src/main.py"), pat)
            self.assertFalse(rx.match("src/test.py"), pat)
            self.assertFalse(rx.match("src//a.py"), pat)
        self.assertTrue(of_model.glob_regex("k8s/[ARt]*").match("k8s/Rx"))
        self.assertFalse(of_model.glob_regex("k8s/[ARt]*").match("k8s/x"))

    def test_an_orphan_area_in_a_worktree_is_its_repository(self):
        # a user organization's structure keeper, 2026-11-12: unowned edits in worktrees showed as '~/<org>/.worktrees'
        import subprocess
        import tempfile
        home = os.path.realpath(os.path.expanduser("~"))
        with tempfile.TemporaryDirectory(dir=home) as root:
            git = ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@t"]
            repo = os.path.join(root, "arb")
            os.makedirs(repo)
            subprocess.run(git + ["init", "-q", repo], check=True)
            subprocess.run(git + ["-C", repo, "commit", "-q", "--allow-empty", "-m", "x"], check=True)
            wt = os.path.join(root, ".worktrees", "fix-a")
            subprocess.run(git + ["-C", repo, "worktree", "add", "-q", wt], check=True)
            org = "~" + root[len(home):]
            self.assertEqual(of_model.area_of(org + "/.worktrees/fix-a/crates/new/x.rs"), org + "/arb")   # by its .git file
            self.assertEqual(of_model.area_of(org + "/.worktrees/gone-b/crates/x.rs"), org + "/.worktrees/gone-b")
            self.assertEqual(of_model.area_of(org + "/.worktrees/arb-gone/crates/x.rs", repos={"arb"}), org + "/arb")
            self.assertEqual(of_model.area_of(org + "/arb-wt/feat/x.rs", repos={"arb"}), org + "/arb")
            self.assertEqual(of_model.area_of(org + "/arb-wt-feat/x.rs", repos={"arb"}), org + "/arb")
            self.assertEqual(of_model.area_of(org + "/arb/.claude/worktrees/x/a.rs"), org + "/arb")
            self.assertEqual(of_model.area_of(org + "/scratch/x.py"), org + "/scratch")
            mc = ev(1, "2026-11-04T10:00Z", "of.mandate_check", "s-search",
                    {"verdict": "unowned", "system": None, "tool_name": "Edit", "router_version": "rt-v5",
                     "path": org + "/.worktrees/arb-old/README.md"})
            built = of_model.build(DOC, [mc], at="2026-11-05T00:00Z")
            self.assertEqual(built["orphan_work"], {org + "/arb": {"bot_search": 1}})
            self.assertEqual(built["map_repos"], ["arb", "infra"])          # the rules' repos for area_of
            self.assertNotIn("map_repos", of_model.snapshot(built))       # no repository names in snapshots

    def test_snapshot_is_stable_and_textless(self):
        m = of_model.build(DOC, [question(1, "2026-11-04T00:00Z", "s-search")], at="2026-11-05T00:00Z", rev="abc")
        s1, s2 = of_model.snapshot(m), of_model.snapshot(m)
        self.assertEqual(s1, s2)
        self.assertNotIn("merge?", s1)
        self.assertNotIn("s-search", s1)   # no session ids in organization snapshots


class MeasuresTest(unittest.TestCase):
    A, B = "2026-11-04T00:00Z", "2026-11-05T00:00Z"

    def rows(self):
        return [
            question(1, "2026-11-04T10:00Z", "s-search"),
            prompt(2, "2026-11-04T10:30Z", "s-search", "да", approval="short", reply_to="e1"),
            question(3, "2026-11-04T12:00Z", "s-op"),
            prompt(4, "2026-11-04T14:00Z", "s-op", "как дела?", cats=["status_poll"], reply_to="e3"),
            question(5, "2026-11-04T20:00Z", "s-search"),                 # open at the window's end
            question(6, "2026-11-04T09:00Z", "s-k8s"),                    # the colleague's, not the founder's
            prompt(7, "2026-11-04T15:00Z", "s-op", "You are a new session", kind="brief"),
            prompt(8, "2026-11-04T14:00:30Z", "s-search", "как дела?", cats=["status_poll"]),  # copy: same minute + text
        ]

    def test_little(self):
        m = of_model.build(DOC, [], at=self.B)
        o = M.owner(m, self.rows(), self.A, self.B)
        self.assertEqual(o["arrivals"], 3)
        self.assertAlmostEqual(o["lambda_per_h"], 3 / 24, places=3)
        # open time: 0.5 h + 2 h + 4 h (censored) = 6.5 h over 24 h
        self.assertAlmostEqual(o["L"], 6.5 / 24, places=3)
        self.assertAlmostEqual(o["W_h"], 6.5 / 3, places=3)
        self.assertAlmostEqual(o["residual"], 0.0, places=3)
        self.assertEqual(o["censored"], 1)
        self.assertEqual(o["answer_delay_min"]["n"], 2)
        self.assertEqual(o["answer_delay_min"]["p50"], 120.0)

    def test_concentration_plumbing_and_throughput(self):
        m = of_model.build(DOC, [], at=self.B)
        o = M.owner(m, self.rows(), self.A, self.B)
        self.assertEqual(o["owner_share_of_human_asks"], round(3 / 4, 3))
        self.assertEqual(o["owner_messages"], 2)       # brief excluded, copy deduplicated
        self.assertEqual(o["plumbing_share"], 0.5)
        self.assertEqual(o["throughput_share"]["share"], 1.0)   # raise + sustain

    def test_moved_on_is_not_an_answer(self):
        rows = [question(100, "2026-11-04T10:00Z", "s-op"),
                ev(101, "2026-11-04T10:30Z", "of.agent_message_in", "s-op", {"from": "k8s_keeper"}),
                ev(1011, "2026-11-04T10:30:30Z", "of.agent_message_out", "s-op", {"to_position": "k8s_keeper"}),
                question(102, "2026-11-04T12:00Z", "s-search"),
                prompt(103, "2026-11-04T12:10Z", "s-search", "да")]
        m = of_model.build(DOC, [], at=self.B)
        o = M.owner(m, rows, self.A, self.B)
        self.assertEqual(o["moved_on"], 1)
        self.assertEqual(o["answer_delay_min"]["n"], 1)          # only the founder's answer
        self.assertEqual(o["answer_delay_min"]["p50"], 10.0)
        self.assertAlmostEqual(o["L"], (0.5 + 30 / 3600 + 1 / 6) / 24, places=3)   # moved-on time still counts in L

    def test_annotation_at_the_same_instant_does_not_close_an_ask(self):
        q = question(140, "2026-11-04T10:00Z", "s-op")
        note = dict(ev(141, "2026-11-04T10:30:00.000Z", "of.paste_sourced", "s-op", {}), source="of")
        ans = dict(prompt(142, "2026-11-04T10:30:00.000Z", "s-op", "да"), source="import")
        m = of_model.build(DOC, [], at=self.B)
        for order in ([q, note, ans], [q, ans, note]):
            k = [k for k in M.asks_of(m, order) if k["event_id"] == "e140"][0]
            self.assertEqual((k["state"], k["closed_by"]), ("answered", "e142"))

    def test_a_question_stays_after_its_own_turn_end(self):
        te = ev(150, "2026-11-04T10:00Z", "of.turn_end", "s-op", {})
        q = question(151, "2026-11-04T10:00Z", "s-op")              # the same instant, written after the turn end
        ans = prompt(152, "2026-11-04T10:20Z", "s-op", "да")
        k = [k for k in M.asks_of(of_model.build(DOC, [], at=self.B), [te, q, ans]) if k["event_id"] == "e151"][0]
        self.assertEqual(k["state"], "answered")

    def test_carry_in_and_in_degree(self):
        rows = [question(110, "2026-11-03T22:00Z", "s-op"), prompt(111, "2026-11-04T02:00Z", "s-op", "ok"),
                ev(112, "2026-11-04T05:00Z", "of.agent_message_in", "s-op", {"text": "Can you look at the PR?", "classifications": {"rq-v0": True}}),
                ev(113, "2026-11-04T05:01Z", "of.agent_message_in", "s-op", {"text": "FYI: deployed", "classifications": {"rq-v0": True}}),
                ev(115, "2026-11-04T05:02Z", "of.agent_message_in", "s-op", {"text": "heads-up, done"}),
                question(114, "2026-11-04T09:00Z", "s-search")]
        m = of_model.build(DOC, [], at=self.B)
        o = M.owner(m, rows, self.A, self.B)
        self.assertEqual((o["carry_in"], o["carry_in_L"]), (1, round(2 / 24, 3)))
        self.assertEqual(o["peer_requests"], 2)                          # the two labelled rq-v0
        self.assertEqual(o["inbound_concentration"], round(1 / 3, 3))   # 1 ask in window, 2 peer requests

    def test_polls_vs_studio(self):
        m = of_model.build(DOC, [], at=self.B)
        views = [ev(90, "2026-11-04T09:00Z", "of.studio_viewed", None, {"tenant": True, "view": "inbox"}),
                 ev(91, "2026-11-04T09:05Z", "of.studio_viewed", None, {"tenant": False, "scope": "unit", "owner": "colleague"})]
        o = M.owner(m, self.rows() + views, self.A, self.B)
        pv = o["polls_vs_studio"]
        self.assertEqual((pv["polls"], pv["views"], pv["recorded"]), (1, 1, True))
        self.assertEqual(pv["days"]["2026-11-04"], {"polls": 1, "views": 1})
        oc = M.owner(m, self.rows() + views, self.A, self.B, who="colleague")
        self.assertEqual(oc["polls_vs_studio"]["views"], 1)
        agent = ev(92, "2026-11-04T10:00Z", "of.studio_viewed", None, {"tenant": True, "view": "works", "requester": "agent:of_server"})
        self.assertEqual(M.owner(m, self.rows() + views + [agent], self.A, self.B)["polls_vs_studio"]["views"], 1)

    def test_colleague_sees_own_asks(self):
        m = of_model.build(DOC, [], at=self.B)
        o = M.owner(m, self.rows(), self.A, self.B, who="colleague")
        self.assertEqual(o["arrivals"], 1)

    def test_dead_end(self):
        m = of_model.build(DOC, [], at="2026-11-06T00:00Z")
        o = M.owner(m, self.rows(), "2026-11-05T00:00Z", "2026-11-06T00:00Z")
        self.assertIn("e5", o["dead_end_asks"])     # open 28 h at the end
        self.assertNotIn("e1", o["dead_end_asks"])

    def test_gate_pairs_only_pinned_questions(self):
        rows = self.rows() + [question(9, "2026-11-04T16:00Z", "s-op", q0=False),
                              prompt(10, "2026-11-04T16:05Z", "s-op", "ок", approval="short", reply_to="e9")]
        m = of_model.build(DOC, [], at=self.B)
        g = M.gate(m, rows, [], self.A, self.B)
        self.assertEqual(g["founder_messages_claude"], 3)
        self.assertEqual(g["answers_to_agent_asks"], 2)        # e9 is q-v1 only
        self.assertEqual(g["bare_yes_answers"], 1)
        self.assertEqual(g["short_approvals"], 2)
        self.assertEqual(g["answer_delay_min"]["p50"], 120.0)  # baseline quantile: element floor(0.5·2) = the larger
        self.assertEqual(g["agent_hours_waiting_on_asks"], 2.5)

    def test_gate_pairs_only_the_last_turn(self):
        # an ask, then a later turn (a reply to a peer), then the founder: not an answer to the ask (baseline §2.6)
        rows = [question(80, "2026-11-04T10:00Z", "s-op"), ev(81, "2026-11-04T10:00:01Z", "of.turn_end", "s-op", {}),
                ev(82, "2026-11-04T10:20Z", "of.turn_end", "s-op", {}),
                prompt(83, "2026-11-04T11:00Z", "s-op", "да", approval="short", reply_to="e80")]
        g = M.gate(of_model.build(DOC, [], at=self.B), rows, [], self.A, self.B)
        self.assertEqual(g["answers_to_agent_asks"], 0)
        g = M.gate(of_model.build(DOC, [], at=self.B), rows[:2] + rows[3:], [], self.A, self.B)
        self.assertEqual(g["answers_to_agent_asks"], 1)

    def test_relay_delivery_log_is_not_a_received_message(self):
        hook = dict(ev(130, "2026-11-04T10:00Z", "of.agent_message_in", "s-op", {"text": "hi", "classifications": {"rq-v0": True}}), source="hook")
        log = dict(hook, event_id="e131", source="of")
        o = M.owner(of_model.build(DOC, [], at=self.B), self.rows() + [hook, log], self.A, self.B)
        self.assertEqual(o["peer_requests"], 1)

    def test_gate_scope_excludes_sessions(self):
        rows = self.rows() + [prompt(11, "2026-11-04T17:00Z", "s-of", "x", cwd="~/organic-framework")]
        m = of_model.build(DOC, [], at=self.B)
        self.assertEqual(M.gate(m, rows, [], self.A, self.B, exclude_cwd=["~/organic-framework"])["founder_messages_claude"], 2)

    def test_concurrency(self):
        idx = [{"session_id": "a", "type": "assistant", "timestamp": "2026-11-04T00:01:00Z"},
               {"session_id": "b", "type": "assistant", "timestamp": "2026-11-04T00:03:00Z"},
               {"session_id": "a", "type": "assistant", "timestamp": "2026-11-04T00:07:00Z"},
               {"session_id": "a", "type": "user", "timestamp": "2026-11-04T00:12:00Z"}]
        c = M.concurrency(idx, of_model.epoch("2026-11-04T00:00Z"), of_model.epoch("2026-11-04T00:20Z"))
        self.assertEqual(c, {"mean": 0.8, "p90": 2, "peak": 2})   # buckets 2, 1, 0, 0

    def test_waits_by_cause(self):
        rows = self.rows() + [ev(20, "2026-11-04T01:00Z", "of.state_declared", "s-op", {"state": "suspended"}),
                              ev(21, "2026-11-04T01:30Z", "of.state_declared", "s-op", {"state": "resumed"})]
        m = of_model.build(DOC, [], at=self.B)
        w = M.waits(m, rows, self.A, self.B)
        self.assertEqual(w["grid"]["bot_operator"]["2026-11-04T01:00:00Z"]["suspended"], 30.0)
        self.assertEqual(w["grid"]["bot_search"]["2026-11-04T10:00:00Z"]["owner"], 30.0)
        self.assertEqual(w["grid"]["bot_operator"]["2026-11-04T12:00:00Z"]["owner"], 60.0)

    def test_inbound_queues(self):
        def q(i, ts, pos, depth, oldest=None, org="acme"):
            return ev(i, ts, "of.inbound_queue", None, {"org": org, "position": pos, "depth": depth,
                                                        "oldest_created_at": oldest}, position=pos)
        rows = [q(40, "2026-11-03T23:00Z", "k8s_keeper", 1, "2026-11-03T22:50Z"),   # carries into the window
                q(41, "2026-11-04T06:00Z", "k8s_keeper", 3, "2026-11-03T22:50Z"),
                q(42, "2026-11-04T12:00Z", "k8s_keeper", 0),
                q(43, "2026-11-04T23:00Z", "bot_operator", 2, "2026-11-04T22:00Z"),
                q(44, "2026-11-04T10:00Z", "bot_operator", 9, "2026-11-04T10:00Z", org="other")]   # not this org
        m = of_model.build(DOC, [], at=self.B, org="acme")
        out = M.inbound_queues(m, rows, self.A, self.B)
        k = out["k8s_keeper"]
        self.assertEqual((k["depth_now"], k["depth_max"], k["oldest_min_now"]), (0, 3, None))
        self.assertEqual(k["depth_avg"], round((1 * 6 + 3 * 6) / 24, 2))
        self.assertEqual(k["backlog_min"], 12 * 60.0)   # the oldest was over 30 min old from 00:00 to 12:00
        o = out["bot_operator"]
        self.assertEqual((o["depth_now"], o["depth_max"], o["oldest_min_now"], o["backlog_min"]), (2, 2, 120.0, 60.0))
        self.assertEqual(o["observed_from"], "2026-11-04T23:00:00Z")
        self.assertEqual(o["depth_avg"], 2.0)

    def test_codex_prompts_counted_apart(self):
        cx = dict(prompt(30, "2026-11-04T18:00Z", "c1", "do it"), harness="codex")
        cx2 = dict(prompt(31, "2026-11-04T18:00:20Z", "c1", "do it"), harness="codex")   # a copy: same minute and text
        m = of_model.build(DOC, [], at=self.B)
        g = M.gate(m, self.rows() + [cx, cx2], [], self.A, self.B)
        self.assertEqual(g["founder_messages_codex"], 1)
        self.assertEqual(g["founder_messages_claude"], 2)
        self.assertIn("codex", M.present(self.rows() + [cx], [], of_model.epoch(self.A), of_model.epoch(self.B)))

    def test_present_marks_missing_inputs(self):
        rows = [ev(1, "2026-11-04T10:00Z", "of.work_record", "s-op", {"author": "founder-gh"})]
        have = M.present(rows, [], of_model.epoch(self.A), of_model.epoch(self.B))
        self.assertEqual(have, {"of.work_record"})
        self.assertEqual([n for n in M.NEEDS["answer_delay_min"] if n not in have], ["of.human_prompt", "of.agent_question"])
        self.assertEqual([n for n in M.NEEDS["agent_prs_merged"] if n not in have], ["agent_authors"])   # the baseline names them

    def test_gate_counts_the_baseline_agent_authors(self):
        pr = lambda i, n, who: ev(i, "2026-11-04T10:00Z", "of.work_record", None,
                                  {"source": "gh", "repo": "o/shop", "number": n, "author": who, "merged_at": "2026-11-04T10:00Z"})
        rows = self.rows() + [pr(50, 1, "founder-gh"), pr(51, 1, "founder-gh"), pr(52, 2, "dana"), pr(53, 3, "founder-gh")]
        m = of_model.build(DOC, [], at=self.B)
        self.assertEqual(M.gate(m, rows, [], self.A, self.B)["agent_prs_merged"], 0)             # no authors named: none
        self.assertEqual(M.gate(m, rows, [], self.A, self.B, agent_authors=("founder-gh",))["agent_prs_merged"], 2)

    def test_overlapping_sources_count_once(self):
        # an ask 10:00-10:30 and a pulse that saw the same wait: 30 minutes, not 60
        pulse = ev(40, "2026-11-04T10:30Z", "of.pulse", None, {"positions": [
            {"position": "bot_search", "kind": "waiting_owner", "since": "2026-11-04T10:00Z"}]})
        w = M.waits(of_model.build(DOC, [], at=self.B), self.rows()[:2] + [pulse], self.A, self.B)
        self.assertEqual(w["grid"]["bot_search"]["2026-11-04T10:00:00Z"], {"owner": 30.0})
        self.assertEqual(w["totals"]["bot_search"]["owner"], 30.0)

    def test_owner_outranks_peer_and_stall_ends_at_life(self):
        rows = [ev(41, "2026-11-04T05:00Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "waiting",
                                                                         "waiting_on": "resource:runner"}),
                ev(42, "2026-11-04T05:10Z", "of.attention", None, {"notification_type": "herdr_blocked", "position": "bot_operator"}),
                ev(43, "2026-11-04T05:20Z", "of.turn_end", "s-op", {}),
                ev(44, "2026-11-04T05:40Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "working"}),
                ev(45, "2026-11-04T07:00Z", "of.stall_detected", None, {"position": "k8s_keeper", "idle_since": "2026-11-04T06:30Z"}),
                ev(46, "2026-11-04T07:15Z", "of.turn_end", "s-k8s", {})]
        w = M.waits(of_model.build(DOC, [], at=self.B), rows, self.A, self.B)
        self.assertEqual(w["grid"]["bot_operator"]["2026-11-04T05:00:00Z"], {"capacity:runner": 30.0, "owner": 10.0})
        self.assertEqual(w["totals"]["k8s_keeper"], {"stalled": 45.0})

    def test_wait_intervals_shape(self):
        ivs = M.wait_intervals(of_model.build(DOC, [], at=self.B), self.rows(), of_model.epoch(self.A), of_model.epoch(self.B))
        ask = next(x for x in ivs if x["source_event"] == "e1")
        self.assertEqual((ask["position"], ask["cause"], ask["session_id"]), ("bot_search", "owner", "s-search"))
        self.assertIsNotNone(ask["to"])
        self.assertIsNone(next(x for x in ivs if x["source_event"] == "e5")["to"])   # still open at the window's end

    def test_declared_peer_wait_in_heatmap(self):
        rows = [ev(30, "2026-11-04T03:00Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "waiting", "waiting_on": "k8s_keeper"}),
                ev(31, "2026-11-04T03:20Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "working"})]
        w = M.waits(of_model.build(DOC, [], at=self.B), rows, self.A, self.B)
        self.assertEqual(w["grid"]["bot_operator"]["2026-11-04T03:00:00Z"]["peer:k8s_keeper"], 20.0)

    def test_check(self):
        targets = {"observations": {
            "plumbing_share": {"W7": 0.248, "tol": {"abs": 0.01}},
            "answer_delay_min": {"W7": {"p50": 2.4, "p90": 43.8}, "tol": {"rel": 0.1, "abs": 0.5}},
            "concurrency_5min": {"W7": {"mean": 2.7, "peak": 27}, "tol": {"mean": {"abs": 0.3}, "peak": {"abs": 2}}}}}
        obs = {"plumbing_share": 0.257, "answer_delay_min": {"p50": 2.8, "p90": 49.0},
               "concurrency_5min": {"mean": 3.1, "peak": 26}}
        res = {(k, s): ok for k, s, _, _, _, ok in M.check(obs, targets, "W7")}
        self.assertTrue(res[("plumbing_share", None)])
        self.assertTrue(res[("answer_delay_min", "p50")])     # within 0.5 min
        self.assertFalse(res[("answer_delay_min", "p90")])    # 5.2 > 4.38
        self.assertFalse(res[("concurrency_5min", "mean")])
        self.assertTrue(res[("concurrency_5min", "peak")])


class AttentionTest(unittest.TestCase):
    NOW = "2026-11-05T12:00Z"

    def att(self, rows):
        m = of_model.build(DOC, [], at=self.NOW)
        return {x["position"]: x for x in M.attention(m, rows, self.NOW)}

    def test_one_row_per_position_across_sources(self):
        rows = judged([question(1, "2026-11-05T10:00Z", "s-search")]) + [
                ev(2, "2026-11-05T09:00Z", "of.agent_question", "s-search",
                   {"source": "declared", "topic_key": "merge-12", "from_position": "bot_search", "to": "founder",
                    "questions": [{"question": "merge #12?"}]})]
        rows.sort(key=lambda r: r["ts"])
        a = self.att(rows)
        x = a["bot_search"]   # also declared waiting_on: owner in the registry
        self.assertEqual(x["kind"], "waiting_owner")
        self.assertEqual(x["since"], "2026-11-05T09:00Z")
        self.assertEqual(sorted(x["sources"]), ["of ask", "question (heuristic)", "registry"])
        self.assertEqual(x["text"], "merge #12?")

    def test_closed_declared_ask_drops_out(self):
        rows = [ev(1, "2026-11-05T09:00Z", "of.agent_question", None,
                   {"source": "declared", "topic_key": "t1", "from_position": "bot_operator", "to": "founder"}),
                ev(2, "2026-11-05T09:30Z", "of.ask_withdrawn", None, {"topic_key": "t1"})]
        self.assertNotIn("bot_operator", self.att(rows))
        rows[1] = ev(2, "2026-11-05T09:30Z", "of.agent_question_answered", None, {"ask_id": "e1"})
        self.assertNotIn("bot_operator", self.att(rows))

    def test_declared_asks_close_by_ids_status_or_prompt(self):
        q = lambda i, topic, sid=None: ev(i, "2026-11-05T09:00Z", "of.agent_question", sid,
                                          {"detected_by": "declared", "source": "declared", "topic_key": topic,
                                           "from_position": "bot_operator", "to": "founder"})
        self.assertNotIn("bot_operator", self.att([q(1, "a"), q(2, "b"),
                                                   ev(3, "2026-11-05T09:10Z", "of.agent_question_answered", None, {"ask_ids": ["e1", "e2"]})]))
        self.assertNotIn("bot_operator", self.att([q(1, "a"), ev(3, "2026-11-05T09:10Z", "of.state_declared", None,
                                                                 {"position": "bot_operator", "state": "working"})]))
        self.assertNotIn("bot_operator", self.att([q(1, "a", sid="s-op"), prompt(3, "2026-11-05T09:10Z", "s-op", "да")]))

    def test_herdr_blocked_is_waiting_on_owner_until_life(self):
        b = ev(1, "2026-11-05T11:00Z", "of.attention", None, {"notification_type": "herdr_blocked", "position": "bot_operator"})
        self.assertEqual(self.att([b])["bot_operator"]["sources"], ["herdr blocked"])
        self.assertNotIn("bot_operator", self.att([b, ev(2, "2026-11-05T11:05Z", "of.turn_end", "s-op", {})]))

    def test_same_topic_asked_twice_is_one_row(self):
        q = lambda i, ts: ev(i, ts, "of.agent_question", None, {"source": "declared", "topic_key": "t1",
                                                                "from_position": "bot_operator", "to": "founder"})
        a = self.att([q(1, "2026-11-05T09:00Z"), q(2, "2026-11-05T10:00Z")])
        self.assertEqual(a["bot_operator"]["sources"], ["of ask"])

    def test_stall_from_pulse_unless_a_reason_is_declared(self):
        rows = [ev(1, "2026-11-05T11:50Z", "of.stall_detected", None, {"position": "bot_operator", "idle_since": "2026-11-05T10:00Z"}),
                ev(2, "2026-11-05T11:51Z", "of.nudge_sent", None, {"position": "bot_operator"}),
                ev(3, "2026-11-05T11:50Z", "of.stall_detected", None, {"position": "k8s_keeper", "idle_since": "2026-11-05T11:00Z"}),
                ev(4, "2026-11-05T11:55Z", "of.state_declared", "s-k8s",
                   {"position": "k8s_keeper", "state": "idle", "reason": "waiting for the maintenance window"}),
                ev(5, "2026-11-05T11:50Z", "of.stall_detected", None, {"position": "colleague"}),
                ev(6, "2026-11-05T11:58Z", "of.turn_end", None, {}, position="colleague")]   # shows life again
        a = self.att(rows)
        self.assertEqual(a["bot_operator"]["kind"], "stalled")
        self.assertEqual(a["bot_operator"]["text"], "nudged 1×")
        self.assertNotIn("k8s_keeper", a)
        self.assertNotIn("colleague", a)

    def test_who_waits_on_whom(self):
        st = ev(1, "2026-11-05T11:00Z", "of.state_declared", "s-op",
                {"position": "bot_operator", "state": "waiting", "waiting_on": "k8s_keeper", "reason": "node pool"})
        ext = ev(2, "2026-11-05T11:00Z", "of.state_declared", "s-k8s",
                 {"position": "k8s_keeper", "state": "waiting", "waiting_on": "external:aws-support"})
        a = self.att([st, ext])
        self.assertEqual((a["bot_operator"]["kind"], a["bot_operator"]["on"]), ("waiting_peer", "k8s_keeper"))
        self.assertEqual(a["k8s_keeper"]["kind"], "waiting_external")

    def test_waiting_on_the_owner_ranks_first(self):
        st = ev(1, "2026-11-05T08:00Z", "of.state_declared", "s-op",
                {"position": "bot_operator", "state": "waiting", "waiting_on": "k8s_keeper"})
        order = [x["position"] for x in M.attention(of_model.build(DOC, [], at=self.NOW), [st], self.NOW)]
        self.assertEqual(order, ["bot_search", "bot_operator"])


class DiagnoseTest(unittest.TestCase):
    A, B = "2026-10-29T00:00Z", "2026-11-05T00:00Z"
    DOC2 = {"systems": {"bot": {"keeper": "bot_operator", "depends_on": [{"system": "k8s", "kind": "enabled_by"}]},
                        "k8s": {"keeper": "k8s_keeper"}, "lonely": {}},
            "positions": [{"name": "bot_operator", "system": "bot", "holder": {"session": "s-op"}},
                          {"name": "k8s_keeper", "system": "k8s", "holder": {"session": "s-k8s"}}]}

    def wr(self, i, systems, author="founder-gh"):
        return ev(i, "2026-11-03T10:00Z", "of.work_record", None, {"author": author, "systems": systems})

    def active(self, sid, days=("2026-10-30", "2026-11-01", "2026-11-03"), name="of.turn_end"):
        return [dict(ev(f"{sid}{d}", f"{d}T10:00Z", name, sid, {}), source="hook") for d in days]

    def diag(self, rows):
        m = of_model.build(self.DOC2, rows, at=self.B)
        return of_diagnose.diagnose(m, rows, self.A, self.B)

    def status(self, d, rule):
        return next(r for r in d["rules"] if r["rule"] == "ap." + rule)

    def test_missing_inputs_block_and_unwritten_rules_say_so(self):
        d = self.diag([self.wr(1, ["bot"])])
        self.assertEqual(self.status(d, "over-coupled")["status"], "blocked")
        self.assertIn("wr.position", self.status(d, "over-coupled")["missing"])
        self.assertEqual(self.status(d, "lingering")["missing"], ["registry.mandate_exit"])
        self.assertIn(self.status(d, "chatty")["status"], ("blocked", "not_built"))

    def test_a_rule_that_raises_fails_alone(self):
        """One rule raising never stops the run: it reads failed, with its error, and the other rules' issues stay
        (2026-11-23: wip_arms may be a map by rung, which a rule comparing a count with one number could not read)."""
        import types
        from unittest import mock
        rows = [self.wr(1, ["bot"])]
        before = self.diag(rows)
        name = next(r["rule"][3:] for r in before["rules"] if r["status"] in ("quiet", "fired"))
        boom = mock.patch.dict(of_diagnose.RULES, {name: lambda *a, **k: 1 > {}})
        with boom:
            d = self.diag(rows)
        row = self.status(d, name)
        self.assertEqual(row["status"], "failed")
        self.assertIn("TypeError", row["error"])
        self.assertEqual(len(d["rules"]), len(before["rules"]))
        self.assertEqual({i["issue_id"] for i in d["issues"] if i["rule"] != "ap." + name},
                         {i["issue_id"] for i in before["issues"] if i["rule"] != "ap." + name})
        html = of_studio._rules_status(types.SimpleNamespace(diagnosis=d))
        self.assertIn(f"failed</span> {name}", html)

    def test_labels(self):
        rows = [self.wr(i, []) for i in range(5)]   # orphan-work's unmapped part (keeperless moved to unkept-system, 2026-11-10)
        iid = of_diagnose.issue_id("orphan-work", ["(unmapped)"])
        ver = next(r["version"] for r in self.diag(rows)["rules"] if r["rule"] == "ap.orphan-work")
        lab = lambda label, v=ver: ev(60, "2026-11-04T10:00Z", "of.issue_labelled", None,
                                      {"issue_id": iid, "rule_version": v, "label": label})
        state = lambda rows: next(i for i in self.diag(rows)["issues"] if i["issue_id"] == iid)["state"]
        self.assertEqual(state(rows), "open")
        self.assertEqual(state(rows + [lab("false_positive")]), "dismissed")
        self.assertEqual(state(rows + [lab("false_positive", "ap.orphan-work@-1")]), "open")   # a new version is judged anew
        self.assertEqual(state(rows + [lab("false_positive", "ap.orphan-work@0")]), "dismissed")  # labels_carry_from: [0]
        self.assertEqual(state(rows + [lab("true_but_not_now")]), "snoozed")

    def test_a_label_counts_only_from_the_owner_the_keeper_or_the_decider(self):
        """of_review on organic-framework PR 630: a label holds over all time, so one from any session, the issue's
        own subject included, would have taken an issue out of the inbox, the digest and the escalations for good."""
        rows = [self.wr(i, []) for i in range(5)]
        iid = of_diagnose.issue_id("orphan-work", ["(unmapped)"])
        ver = next(r["version"] for r in self.diag(rows)["rules"] if r["rule"] == "ap.orphan-work")
        m = of_model.build(self.DOC2, rows, at=self.B)
        lab = lambda n, by, label="false_positive", position=None, session=None: dict(   # as `of issues label` writes it
            ev(f"l{n}", f"2026-11-0{n}T10:00Z", "of.issue_labelled", session,
               dict({"issue_id": iid, "rule_version": ver, "label": label}, **({"by": by} if by else {}))),
            position=position if position is not None else (by if by not in (None, "owner") else None))
        get = lambda labels: next(i for i in of_diagnose.diagnose(m, rows, self.A, self.B, label_rows=labels)["issues"]
                                  if i["issue_id"] == iid)
        self.assertEqual(get([lab(1, "owner")])["state"], "dismissed")
        self.assertEqual(get([lab(1, None)])["state"], "dismissed")                  # no writer recorded: the owner's shell
        i = get([lab(1, "bot_operator")])                                             # neither keeper nor decider
        self.assertEqual(i["state"], "open")
        self.assertEqual((i["label_not_counted"]["by"], i["label_not_counted"]["label"]), ("bot_operator", "false_positive"))
        self.assertIn("neither the owner", i["label_not_counted"]["why"])
        self.assertEqual(get([lab(1, None, position="bot_operator")])["state"], "open")   # the event's position writes it
        i = get([lab(1, "owner"), lab(2, "bot_operator", "true_positive")])           # a later one that does not count
        self.assertEqual((i["state"], i["label_not_counted"]["label"]), ("dismissed", "true_positive"))
        self.assertNotIn("label_not_counted", get([lab(1, "bot_operator"), lab(2, "owner")]))
        # the writer is what the event records, never the payload's word (of_review on PR 630)
        i = get([lab(1, "owner", position="bot_operator")])                         # a position's event saying owner
        self.assertEqual((i["state"], i["label_not_counted"]["by"]), ("open", "bot_operator"))
        i = get([lab(1, "owner", session="s-op")])                                  # bot_operator's session saying owner
        self.assertEqual((i["state"], i["label_not_counted"]["by"]), ("open", "bot_operator"))
        i = get([lab(1, "k8s_keeper", position="", session=None)])                  # a position named in the payload only
        self.assertEqual(i["state"], "open")
        self.assertIn("named in the payload only", i["label_not_counted"]["by"])
        self.assertEqual(get([lab(1, "owner", session="s-gone")])["state"], "open")  # a session no position holds
        hist = of_diagnose.label_history([lab(1, "owner", position="bot_operator")])
        self.assertEqual((hist[iid][0]["by"], hist[iid][0]["by_claimed"]), ("bot_operator", "owner"))
        issue = {"affected": ["ops_a", "ops_b"], "decider_position": "unit_lead"}
        self.assertIsNone(of_diagnose.may_label("keeper_k", issue, "keeper_k"))
        self.assertIsNone(of_diagnose.may_label("unit_lead", issue, "keeper_k"))      # the unit owner it routes to
        self.assertIn("only the owner", of_diagnose.may_label("ops_a", issue, "keeper_k"))
        self.assertIn("only the owner", of_diagnose.may_label("keeper_k", dict(issue, affected=["keeper_k"]), "keeper_k"))
        self.assertIsNone(of_diagnose.may_label("owner", dict(issue, affected=["keeper_k"]), "keeper_k"))

    def test_shared_doers_a_keeper_change_and_an_issue_naming_its_decider(self):
        """of_review's notes on PR 630: each of a shared work's doers labels its issue; a label is judged by the keeper
        of its own time; an issue routed to a position it names is the owner's to label, and says so."""
        doers = {"affected": ["w1"], "decider": "doer", "decider_position": "alice, bob"}
        self.assertIsNone(of_diagnose.may_label("alice", doers, "keeper_k"))
        self.assertIsNone(of_diagnose.may_label("bob", doers, "keeper_k"))
        self.assertIsNotNone(of_diagnose.may_label("carol", doers, "keeper_k"))
        history = [(100.0, {"org": "old_k"}), (200.0, {"org": "new_k"})]
        self.assertEqual([of_model.keeper_at("/x", "org", t, history) for t in (50, 150, 250)], [None, "old_k", "new_k"])
        model = {"systems": {"org": {"kind": "creating", "keeper": "new_k"}}}
        kf = of_diagnose.keeper_then(model, {"keeper_at": lambda sysid, t: of_model.keeper_at("/x", sysid, t, history)},
                                     "new_k")
        at = lambda t: {"ts": of_model.iso(t)}
        self.assertEqual((kf(at(150)), kf(at(250)), kf(at(50))), ("old_k", "new_k", "new_k"))   # unknown: the keeper now
        self.assertEqual(of_diagnose.keeper_then(model, None, "new_k")(at(150)), "new_k")         # no history given
        i = {"issue_id": "x", "rule_version": "ap.r@0", "state": "open", "affected": ["p1"], "decider": "structure_keeper",
             "decider_position": "new_k"}
        lab = lambda by, t: {"by": by, "label": "false_positive", "rule_version": "ap.r@0", "ts": of_model.iso(t)}
        self.assertEqual(of_diagnose.label_issue(dict(i), [lab("old_k", 150)], kf, 300)["state"], "dismissed")
        self.assertEqual(of_diagnose.label_issue(dict(i), [lab("old_k", 250)], kf, 300)["state"], "open")
        named = of_diagnose.label_issue(dict(i, affected=["new_k"]), [lab("new_k", 250)], kf, 300)
        self.assertEqual(named["state"], "open")
        self.assertIn("names new_k, the position it routes to", named["owner_labels_only"])
        self.assertIn("tells the rule's keeper", named["owner_labels_only"])        # of_architect, 2026-11-24
        self.assertIn("never asked for", named["owner_labels_only"])
        self.assertNotIn("owner_labels_only", of_diagnose.label_issue(dict(i), [], kf, 300))

    def test_a_label_older_than_the_rows_still_holds(self):
        """A label is the one stored part: read over all time, never only the window's rows (2026-11-24: the render
        read 9 days, and an issue of_architect dismissed on 2026-11-14 was open again in the inbox)."""
        rows = [self.wr(i, []) for i in range(5)]
        iid = of_diagnose.issue_id("orphan-work", ["(unmapped)"])
        ver = next(r["version"] for r in self.diag(rows)["rules"] if r["rule"] == "ap.orphan-work")
        m = of_model.build(self.DOC2, rows, at=self.B)
        lab = lambda at, label="false_positive": ev(f"l{at}", at, "of.issue_labelled", None,
                                                   {"issue_id": iid, "rule_version": ver, "label": label})
        state = lambda labels: next(i for i in of_diagnose.diagnose(m, rows, self.A, self.B, label_rows=labels)["issues"]
                                    if i["issue_id"] == iid)["state"]
        self.assertEqual(state([lab("2026-10-01T10:00Z")]), "dismissed")          # long before the rows' window
        self.assertEqual(state([]), "open")                                       # given: the rows' own are not read
        self.assertEqual(state([lab("2026-10-01T10:00Z"), lab("2026-11-04T10:00Z", "true_positive")]), "open")
        self.assertEqual(state([lab("2026-12-01T10:00Z")]), "open")               # after the moment diagnosed

    def test_parts_run_when_their_inputs_exist(self):
        d = self.diag([self.wr(i, ["lonely"]) for i in range(5)] + [self.wr(9, [])])
        st = self.status(d, "orphan-work")
        self.assertEqual(st["status"], "fired")
        self.assertEqual(sorted(st["parts_blocked"]), ["cluster"])          # no mandate_check yet
        parts = {i["part"]: i for i in d["issues"] if i["rule"] == "ap.orphan-work"}
        self.assertEqual(parts["unmapped"]["decider"], "structure_keeper")
        self.assertEqual(parts["unmapped"]["score_terms"]["m_decide"], 3)
        self.assertNotIn("keeperless", parts)   # orphan-work@3: moved to unkept-system, the structure keeper's
        self.assertEqual(next(i for i in d["issues"] if i["rule"] == "ap.unkept-system")["decider"], "structure_keeper")

    def test_functions_match_the_cli(self):
        import importlib.machinery
        import importlib.util
        loader = importlib.machinery.SourceFileLoader("of_cli_fn", os.path.join(os.path.dirname(__file__), "..", "bin", "of"))
        mod = importlib.util.module_from_spec(importlib.util.spec_from_loader("of_cli_fn", loader))
        loader.exec_module(mod)
        self.assertEqual(tuple(mod.MANAGEMENT_FUNCTIONS), of_model.MANAGEMENT_FUNCTIONS)

    def owner_doc(self):
        return {"systems": {"acme": {"kind": "creating", "keeper": "acme_org"},
                            "bot": {"keeper": "bot_operator"}, "k8s": {"keeper": "k8s_keeper"}},
                "positions": [{"name": n, "system": s, "holder": {"session": f"s-{n}"}}
                              for n, s in (("bot_operator", "bot"), ("k8s_keeper", "k8s"), ("acme_org", "acme"),
                                           ("bot_search", "bot"), ("bot_nonce", "bot"))]}

    def test_sender_from_the_matching_out_message(self):
        doc = self.owner_doc()
        out = ev(500, "2026-11-03T10:00:00Z", "of.agent_message_out", "s-bot_search", {"text": "Owner's yes to deploy  the pool", "to": "x"})
        inn = ev(501, "2026-11-03T10:00:03Z", "of.agent_message_in", "s-bot_nonce",
                 {"text": '<cross-session-message from="uds:/tmp/9.sock" from-name="pool-rfc">Owner\'s yes to deploy the pool'})
        late = ev(502, "2026-11-03T11:00:00Z", "of.agent_message_in", "s-bot_nonce",
                  {"text": '<cross-session-message from="uds:/tmp/9.sock" from-name="pool-rfc">Owner\'s yes to deploy the pool'})
        m = of_model.build(doc, [out, inn, late], at=self.B)
        got = [(r["event_id"], p, how) for r, p, _, how in of_model.message_senders(m, [out, inn, late], of_model.epoch(self.A), of_model.epoch(self.B))]
        self.assertEqual(got, [("e501", "bot_search", "out"), ("e502", None, None)])   # outside ±5 s, no alias
        sub = ev(503, "2026-11-03T12:00:00Z", "of.agent_message_in", "s-bot_nonce",
                 {"text": '<agent-message from="a3b3994c9dab0352b">done'})
        rows = [out, inn, late, sub]
        self.assertEqual(of_model.unresolved_senders(m, rows, of_model.epoch(self.A), of_model.epoch(self.B)),
                         {"pool-rfc": 1})                                           # the subagent is left out

    def test_registry_unconfirmed(self):
        doc = {"systems": {"lonely": {"confirm": True, "doubt": "one system or two?"},
                           "c": {"keeper": "bot_operator", "confirm": ["keeper"]}, "g": {"keeper": "bot_operator", "confirm": ["grain"]}},
               "positions": [{"name": "bot_operator", "system": "c", "holder": {"session": "s-op"}}]}
        m = of_model.build(doc, [], at=self.B)
        cat = of_diagnose.catalogue()
        mk = lambda aff: of_diagnose.mark_unconfirmed(m, of_diagnose.issue(cat, "orphan-work", aff, {}, "x", part="keeperless"))["evidence"]
        self.assertEqual(mk(["lonely"]), {"registry_unconfirmed": True, "unconfirmed": {"lonely": "one system or two?"}})
        self.assertTrue(mk(["c"])["keeper_unconfirmed"])          # confirm lists keeper
        self.assertNotIn("keeper_unconfirmed", mk(["g"]))          # grain only
        self.assertEqual(mk(["c", "g"])["unconfirmed_what"], ["grain", "keeper"])

    def test_inbound_backlog_merges_into_the_broker(self):
        cat = of_diagnose.catalogue()
        broker = of_diagnose.issue(cat, "bottleneck-broker", ["k8s_keeper"], {"inbound_share": 0.4}, "x")
        ib = of_diagnose.issue(cat, "inbound-backlog", ["k8s_keeper"], {"backlog_h": 6.0}, "y", part="overload")
        other = of_diagnose.issue(cat, "inbound-backlog", ["bot_operator"], {"backlog_h": 3.0}, "z", part="overload")
        status = [{"rule": "ap.inbound-backlog", "issues": 2, "status": "fired"}]
        out = of_diagnose.merge_into(cat, [broker, ib, other], status)
        self.assertEqual([i["rule"] for i in out], ["ap.bottleneck-broker", "ap.inbound-backlog"])
        self.assertEqual(out[0]["evidence"]["merged"][ib["rule_version"]], {"backlog_h": 6.0, "part": "overload"})
        self.assertEqual((status[0]["issues"], status[0]["status"]), (1, "fired"))

    def test_kinds_needed_cover_the_catalogue(self):
        k = of_diagnose.kinds_needed()
        for n in ("of.work_record", "of.agent_message_out", "of.issue_labelled", "of.compaction"):
            self.assertIn(n, k)
        k = of_diagnose.kinds_needed({"rules": {"r": {"needs": ["of.a"], "reads": ["of.b", "not-a-kind"]},
                                                "q": {"needs": {"x": ["of.c"]}, "reads": ["of.d"]}}})
        self.assertTrue({"of.a", "of.b", "of.c", "of.d"} <= set(k))                     # `reads` load too
        self.assertNotIn("not-a-kind", k)


class DelegationTest(unittest.TestCase):
    NOW = "2026-11-05T00:00Z"
    DOC = {"systems": {"acme": {"kind": "creating", "keeper": "acme_org"}, "k8s": {"keeper": "k8s_keeper"},
                       "bot": {"keeper": "bot_operator"}},
           "units": {"platform": {"owner": "plat_owner", "systems": ["k8s"]}, "trading": {"owner": "founder_pos", "systems": ["bot"]}},
           "delegations": [{"id": "del-1", "unit": "platform", "systems": ["k8s"], "positions": ["k8s_keeper"],
                            "from_owner": "founder_pos", "to_owner": "plat_owner", "review": "2026-12-01",
                            "reporting": {"escalate_when": ["ask.blocking", "issue.severity >= high", "budget_used > 80%"]}}],
           "positions": [{"name": "k8s_keeper", "system": "k8s", "holder": {"session": "s-k8s"}},
                         {"name": "plat_owner", "system": "k8s", "holder": {"runtime": "human"}},
                         {"name": "bot_operator", "system": "bot", "holder": {"session": "s-op"}},
                         {"name": "acme_org", "system": "acme"}]}

    def test_asks_route_to_the_unit_owner(self):
        m = of_model.build(self.DOC, [], at=self.NOW)
        self.assertEqual(m["positions"]["k8s_keeper"]["accountable"], "plat_owner")
        self.assertEqual(m["positions"]["k8s_keeper"]["delegation"], "del-1")
        self.assertEqual(m["positions"]["bot_operator"]["accountable"], "founder")   # trading is not delegated
        rows = [question(1, "2026-11-04T10:00Z", "s-k8s"), question(2, "2026-11-04T10:00Z", "s-op")]
        self.assertEqual([k["position"] for k in M.asks_of(m, rows)], ["bot_operator"])
        self.assertEqual([k["position"] for k in M.asks_of(m, rows, who="plat_owner")], ["k8s_keeper"])

    def test_delegation_takes_effect_when_applied(self):
        doc = dict(self.DOC, delegations=[dict(self.DOC["delegations"][0], diff="sd-1")])
        m = of_model.build(doc, [], at=self.NOW)
        applied = ev(5, "2026-11-04T12:00Z", "of.diff_applied", None, {"id": "sd-1", "kind": "delegate"})
        rows = [question(1, "2026-11-04T10:00Z", "s-k8s"), applied, question(2, "2026-11-04T14:00Z", "s-k8s")]
        self.assertEqual([k["event_id"] for k in M.asks_of(m, rows)], ["e1"])                    # before: the founder's
        self.assertEqual([k["event_id"] for k in M.asks_of(m, rows, who="plat_owner")], ["e2"])   # after: the unit owner's

    def test_delegation_review_measures(self):
        doc = dict(self.DOC, delegations=[dict(self.DOC["delegations"][0], diff="sd-1")])
        m = of_model.build(doc, [], at=self.NOW)
        rows = [question(1, "2026-11-04T10:00Z", "s-k8s"), prompt(2, "2026-11-04T10:05Z", "s-k8s", "да"),
                ev(3, "2026-11-04T12:00Z", "of.diff_applied", None, {"id": "sd-1", "kind": "delegate"}),
                question(4, "2026-11-04T14:00Z", "s-k8s"), question(5, "2026-11-04T15:00Z", "s-op")]
        rec = doc["delegations"][0]
        before = M.delegation_review(m, rows, "2026-11-04T00:00Z", "2026-11-04T12:00Z", rec)
        after = M.delegation_review(m, rows, "2026-11-04T12:00Z", "2026-11-05T00:00Z", rec)
        self.assertEqual((before["founder"]["asks"], before["founder"]["founder_messages_in_unit"]), (1, 1))
        self.assertEqual(before["founder"]["answer_delay_min"]["p50"], 5.0)
        self.assertEqual((after["founder"]["asks"], after["unit_owner_side"]["asks"]), (0, 1))
        self.assertEqual(after["founder"]["unit_share_of_founder_asks"], 0.0)   # the founder's one ask is bot_operator's
        self.assertEqual(M.dotted(after, "unit_owner_side.asks"), 1)
        self.assertEqual(after["founder"]["founder_asks_total"], 1)

    def test_delegation_series_matches_the_review_at_each_point(self):
        doc = dict(self.DOC, delegations=[dict(self.DOC["delegations"][0], diff="sd-1")])   # not applied: asks go to the founder
        rec = doc["delegations"][0]
        m = of_model.build(doc, [], at=self.NOW)
        rows = [question(1, "2026-11-04T10:00Z", "s-k8s"), prompt(2, "2026-11-04T10:05Z", "s-k8s", "да"),
                question(3, "2026-11-04T14:00Z", "s-k8s"), prompt(4, "2026-11-04T16:00Z", "s-k8s", "ок"),
                question(5, "2026-11-04T20:00Z", "s-k8s"),
                ev(6, "2026-11-06T00:00Z", "of.diff_applied", None, {"id": "sd-1", "kind": "delegate"})]   # after the window
        a = of_model.epoch("2026-11-04T00:00Z")
        offs = [h * 3600 for h in (11, 15, 17, 21, 24)]
        series = M.delegation_series(m, rows, a, a + 86400, rec, offs)
        for off, x in zip(offs, series):
            one = M.delegation_review(m, rows, a, a + off, rec)
            for k in ("asks", "answered", "open_at_end", "agent_hours_waited", "founder_messages_in_unit"):
                self.assertEqual(x["founder"][k], one["founder"][k], (off, k))
        self.assertEqual([x["founder"]["asks"] for x in series], [1, 2, 2, 3, 3])
        self.assertEqual(series[-1]["founder"]["by_position"], {"k8s_keeper": 3})

    def _review(self, predictions, extra_rows=(), agent_owner=False):
        import tempfile
        from unittest import mock
        doc = dict(self.DOC, delegations=[dict(self.DOC["delegations"][0], id="del-t", diff="sd-1")])
        if agent_owner:
            doc["positions"] = [dict(p, holder={"session": "s-plat"}) if p["name"] == "plat_owner" else p for p in doc["positions"]]
        rec = doc["delegations"][0]
        m = of_model.build(doc, [], at="2026-11-12T00:00Z")
        with tempfile.TemporaryDirectory() as repo:
            os.makedirs(os.path.join(repo, "reports", "delegations"))
            with open(os.path.join(repo, "reports", "delegations", "del-t.yaml"), "w") as fh:
                fh.write('baseline: {window: ["2026-11-01T00:00Z", "2026-11-08T00:00Z"], founder: {asks: 4}}\n'
                         'review_window: ["2026-11-08T00:00Z", "2026-11-15T00:00Z"]\n'
                         f'predictions: {predictions}\n')
            # baseline: 2 asks on day 1, 2 more on day 6; review: 2 asks on day 1; applied after both windows
            rows = [question(i, ts, "s-k8s") for i, ts in enumerate(
                ["2026-11-01T10:00Z", "2026-11-01T11:00Z", "2026-11-06T10:00Z", "2026-11-06T11:00Z",
                 "2026-11-08T10:00Z", "2026-11-08T11:00Z"], 1)] + list(extra_rows)
            rows.append(ev(9, "2026-11-20T00:00Z", "of.diff_applied", None, {"id": "sd-1", "kind": "delegate"}))

            class D:
                pass
            d = D()
            d.repo, d.rows, d.now = repo, rows, of_model.epoch("2026-11-09T00:00Z")
            d.rows_between = lambda a, b: [r for r in rows if of_model.epoch(r["ts"]) < b]   # drops the diff_applied
            d.delegations_effective = lambda: of_model.delegation_effective(rows)
            with mock.patch.object(of_studio, "_review_cache_path", lambda rid: os.path.join(repo, f"cache-{rid}.json")):
                return of_studio.delegation_review(d, m, rec)

    def test_review_pace_against_the_baseline_point(self):
        rv = self._review('[{metric: founder.asks, op: "<=", value: 2}]')
        r = rv["rows"][0]
        self.assertEqual((r["baseline_ours"], r["baseline_same_point"], r["observed"]), (4, 2, 2))
        self.assertEqual(r["expected_now"], 1.0)        # 2 × (2 of 4 reached by day 1)
        self.assertIs(r["on_track"], False)
        self.assertFalse(r["decided"])
        self.assertFalse(rv["early"])
        self.assertIn("off pace", of_studio._pace_word(r, rv)[0])

    def test_review_settles_a_growing_measure_past_its_value(self):
        rv = self._review('[{metric: founder.asks, op: "<=", value: 1}, {metric: founder.asks, op: ">=", value: 2}]')
        low, high = rv["rows"]
        self.assertEqual((low["on_track"], low["decided"]), (False, True))
        self.assertEqual(of_studio._pace_word(low, rv)[0], "missed for the week")
        self.assertEqual((high["on_track"], high["decided"]), (True, True))
        self.assertIn("1 met for the week, 1 missed for the week", of_studio._review_html(rv))

    def test_review_shape_and_unmeasurable_for_the_unit_owner(self):
        preds = ('[{metric: unit_owner_side.asks, op: ">=", value: 10}, '
                 '{metric: unit_owner_side.answer_delay_min.p50, op: "<=", value: 5}]')
        rv = self._review(preds, agent_owner=True)
        asks, delay = rv["rows"]
        self.assertEqual(asks["shape"], "founder.asks")   # no baseline curve: the founder asks' shape, 2 of 4 by day 1
        self.assertEqual(asks["expected_now"], 5.0)
        self.assertNotEqual(delay["on_track"], "unmeasurable")   # of_asks v6: the asked position's reply closes the ask
        rv = self._review('[{metric: founder.asks, op: "<=", value: 9, unmeasurable: "re-derive pending"}]')
        self.assertEqual((rv["rows"][0]["on_track"], rv["rows"][0]["unmeasurable"]), ("unmeasurable", "re-derive pending"))
        self.assertIn("unmeasurable", of_studio._pace_word(rv["rows"][0], rv)[0])

    def test_unit_owner_answers_and_escalated_copies(self):
        rec = self.DOC["delegations"][0]   # no diff: in effect from the start
        m = of_model.build(self.DOC, [], at=self.NOW)
        decl = lambda i, ts, to, **kw: ev(i, ts, "of.agent_question", "s-k8s", dict(
            {"detected_by": "declared", "source": "declared", "from_position": "k8s_keeper", "to": to,
             "questions": [{"question": "go?"}]}, **kw))
        rows = [decl(1, "2026-11-04T10:00Z", "plat_owner"),
                ev(2, "2026-11-04T10:10Z", "of.agent_message_in", "s-k8s", {"from": "acme:plat_owner", "via": "relay",
                                                                             "reply_to": "e1"}),   # names the ask
                ev(3, "2026-11-04T11:00Z", "of.permission_request", "s-k8s", {"tool_name": "Bash"}),
                ev(4, "2026-11-04T11:02Z", "of.turn_end", "s-k8s", {}),          # the tool ran: approved in the keeper's pane
                ev(5, "2026-11-04T12:00Z", "of.agent_question", None,
                   {"detected_by": "declared", "source": "escalated", "from_position": "k8s_keeper", "to": "founder",
                    "escalated_from": "e1", "questions": [{"question": "go?"}]}, position="plat_owner")]
        r = M.delegation_review(m, rows, "2026-11-04T00:00Z", "2026-11-05T00:00Z", rec)
        o, f = r["unit_owner_side"], r["founder"]
        self.assertEqual((o["asks"], o["answered"], o["closed_otherwise"]), (2, 1, 1))   # the reply counts, the pane's approval not
        self.assertEqual(o["answer_delay_min"]["p50"], 10.0)
        self.assertEqual((f["asks"], f["escalated_copies"], f["by_position"]), (1, 1, {"k8s_keeper": 1}))
        self.assertEqual(f["escalated_by_position"], {"k8s_keeper": 1})
        rows = rows[:1] + [dict(rows[1], event_id="e9", payload={"from": "acme:plat_owner", "via": "relay"})] + rows[2:]
        o = M.delegation_review(m, rows, "2026-11-04T00:00Z", "2026-11-05T00:00Z", rec)["unit_owner_side"]
        self.assertEqual((o["asks"], o["answered"], o["closed_otherwise"]), (2, 0, 1))   # names no ask: answers nothing

    def test_unit_owner_yes_rule(self):
        rec = self.DOC["delegations"][0]
        m = of_model.build(self.DOC, [], at=self.NOW)
        hdr = "Message from acme:plat_owner (via relay, authority: none: no grant; msg 1)\n"
        msg = lambda i, sid, text, frm="acme:plat_owner", **cl: ev(i, "2026-11-04T10:00Z", "of.agent_message_in", sid,
                                                                    {"from": frm, "via": "relay", "text": hdr + text,
                                                                     "classifications": cl})
        pr = lambda i, n, title: ev(i, "2026-11-04T12:00Z", "of.work_record", None, {
            "source": "gh", "repo": "o/infra", "number": n, "author": "vp", "merged_at": "2026-11-04T12:00Z",
            "title": title, "systems": ["k8s"]})
        rows = [msg(1, "s-k8s", "yes: merge #80 on green CI, my routine yes"),
                msg(2, "s-k8s", "platform_owner: the founder said YES to the package"),     # relaying the founder's yes
                msg(3, "s-k8s", "platform_owner: approved, apply from main at 16:00"),
                msg(4, "s-plat", "can I merge #81?", frm="acme:k8s_keeper", **{"rq-v0": True}),
                pr(5, 80, "node pools: taints"), pr(6, 81, 'Revert "node pools: taints"'), pr(7, 82, "other")]
        doc = dict(self.DOC, positions=[dict(p, holder={"session": "s-plat"}) if p["name"] == "plat_owner" else p
                                        for p in self.DOC["positions"]])
        m = of_model.build(doc, [], at=self.NOW)
        y = M.unit_owner_yes(m, rows, "2026-11-04T00:00Z", "2026-11-05T00:00Z", rec)
        self.assertEqual((y["messages_to_keepers"], y["owner_yes"], y["requests_from_keepers"]), (3, 2, 1))
        self.assertEqual((y["unit_prs_merged"], y["yes_prs"]), (2, ["o/infra#80"]))
        self.assertEqual((y["reverts_of_yes_merges"], y["reverts_in_unit"]), (1, 1))
        self.assertEqual(y["reverted"]["of_yes_merges"], [{"pr": "o/infra#80", "revert": "o/infra#81"}])
        # of_field-analyst's hand check of uy-v0: the four it missed, the two relays it took, the standing yes
        yes = lambda t: M.yes_sentences(t)
        self.assertTrue(yes("A) yes: merge #761 on green CI")[0])
        self.assertTrue(yes("Thanks. Merging #771 afterwards is a routine yes from me.")[0])
        self.assertTrue(yes("#772 as updated is fine. Merge after the window.")[0])
        self.assertTrue(yes("Checked the plan; go ahead and apply it from main at 16:00.")[0])
        self.assertFalse(yes("platform_owner: the founder said YES to the offboarding package, merge it today")[0])
        self.assertFalse(yes("founder yes 9e2bd3fe covers the merge of #80")[0])
        self.assertEqual(yes("Standing routine yes inside the unit: you may force-push your own PR branches."), ([], True))
        self.assertFalse(M.is_unit_owner_yes("yes, I read it"))   # no merge, apply, push or PR
        self.assertEqual(yes("platform_owner: standing founder yes (ask 47f5527d): you may push PR branches."), ([], False))
        self.assertEqual(yes("Note: the org-wide rule (founder) applies. You may push your OWN branches without a yes."), ([], False))
        self.assertFalse(yes("Yours: GitHub deploy keys, fine-grained PATs approved for the org, Mergify, branch protections.")[0])
        self.assertFalse(yes("aws_keeper: three founder answers. (1) H9 #77 YES (77bf16a2): apply tags only. (2) H2 #78 yes: merge it.")[0])
        self.assertFalse(yes("yes: merge #90, the founder's go (9e2bd3fe).")[0])          # an ask id: the founder's answer
        self.assertTrue(yes("The founder said yes to the package. Merge #770 on green CI as my routine yes.")[0])

    def test_org_less_closures_follow_their_ask(self):
        org = {"name": "acme", "paths": ["~/acme"]}
        q = ev(1, "2026-11-04T10:00Z", "of.agent_question", "s-k8s")
        rec = ev(2, "2026-11-04T11:00Z", "of.agent_question_answered", None,
                 {"ask_id": "e1", "ask_ids": ["e1"], "via": "reconcile", "reason": "dialog_closed"}, cwd=None)
        other = ev(3, "2026-11-04T11:00Z", "of.ask_withdrawn", None, {"ask_id": "e99"}, cwd=None)
        kept = [r["event_id"] for r in of_studio.org_rows([q, rec, other], org, [])]
        self.assertEqual(kept, ["e1", "e2"])

    def test_escalation_on_severity_and_unmeasured_budget(self):
        m = of_model.build(self.DOC, [], at=self.NOW)
        crit = dict(of_diagnose.issue(of_diagnose.catalogue(), "fragmented-ownership", ["k8s", "k8s_keeper"], {}, "x",
                                      critical=True, part="runtime"))
        esc = {x["condition"]: x for x in of_diagnose.escalations(m, {"issues": [crit]})}
        self.assertNotIn("ask.blocking", esc)                          # of pulse's condition
        self.assertEqual(esc["issue.severity >= high"]["status"], "fired")
        self.assertEqual(esc["budget_used > 80%"]["status"], "not_measured")
        self.assertEqual(of_diagnose.escalations(m, {"issues": []})[0]["status"], "quiet")
        esc = {x["condition"]: x for x in of_diagnose.escalations(m, {"issues": []},
                                                                  {"platform": {"used": 900, "budget": 1000, "share": 0.9}})}
        self.assertEqual(esc["budget_used > 80%"]["status"], "fired")
        esc = {x["condition"]: x for x in of_diagnose.escalations(m, {"issues": []},
                                                                  {"platform": {"usd_used": 900, "usd_budget": 1000, "usd_share": 0.9}})}
        self.assertEqual(esc["budget_used > 80%"]["status"], "fired")             # dollars alone can fire it

    def test_issues_inside_a_delegated_unit_go_to_its_owner(self):
        m = of_model.build(self.DOC, [], at=self.NOW)
        cat = of_diagnose.catalogue()
        inside = of_diagnose.route_to_unit(m, of_diagnose.issue(cat, "orphan-work", ["k8s"], {}, "x", part="keeperless"))
        across = of_diagnose.route_to_unit(m, dict(of_diagnose.issue(cat, "coordination-gap", ["k8s", "bot"], {}, "y"),
                                                   decider="owner"))   # the decider as the test's, not the catalogue's
        self.assertEqual((inside["decider"], inside["decider_position"], inside["unit"]), ("unit_owner", "plat_owner", "platform"))
        self.assertEqual(across["decider"], "owner")
        # unit_owner_or_structure_keeper: the unit owner inside a delegated unit, else the structure keeper
        either = lambda affected, **kw: of_diagnose.route_to_unit(
            m, dict(of_diagnose.issue(cat, "coordination-gap", affected, {}, "z"), decider=of_diagnose.EITHER, **kw), "acme_org")
        got = either(["k8s"])
        self.assertEqual((got["decider"], got["decider_position"], got["unit"]), ("unit_owner", "plat_owner", "platform"))
        got = either(["k8s", "bot"])
        self.assertEqual((got["decider"], got["decider_position"]), ("structure_keeper", "acme_org"))
        self.assertNotIn("unit", got)
        got = either(["k8s"], critical=True)                                    # a critical one is not routed
        self.assertEqual((got["decider"], got["decider_position"]), ("structure_keeper", "acme_org"))
        got = of_diagnose.route_to_unit(m, dict(of_diagnose.issue(cat, "coordination-gap", ["k8s", "bot"], {}, "z"),
                                                decider=of_diagnose.EITHER))
        self.assertEqual(got["decider_position"], of_model.structure_keeper(m))   # no keeper given: the model's

    def test_founder_sees_the_delegated_unit_as_one_row(self):
        dd = of_studio.Data.__new__(of_studio.Data)
        dd.orgs, dd.org, dd.now = ["acme"], "acme", of_model.epoch(self.NOW)
        dd.a, dd.b, dd.unit = dd.now - 7 * 86400, dd.now, None
        dd.rows = [question(1, "2026-11-04T10:00Z", "s-k8s")]
        dd.compute(of_model.build(self.DOC, dd.rows, at=dd.now, org="acme", rev="x", window_h=168))
        row = next(u for u in dd.rollup if u["owner"] == "plat_owner")
        self.assertEqual((row["unit"], row["delegation"], row["open_asks"]), ("platform", "del-1", 1))
        self.assertNotIn("k8s_keeper", [x["position"] for x in dd.attention])   # not in the founder's inbox
        self.assertIn("del-1", of_studio.render("owner", dd))


class StudioTest(unittest.TestCase):
    def data(self, rows=(), unit=None):
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now = ["acme"], "acme", of_model.epoch("2026-11-05T00:00Z")
        d.a, d.b = d.now - 7 * 86400, d.now
        d.rows = list(rows)
        d.unit = unit
        d.compute(of_model.build(DOC, d.rows, at=d.now, org="acme", rev="undated:x", window_h=168), unit)
        return d

    def test_the_diagnosis_reads_every_label_of_the_organization(self):
        """The render's rows span 9 days; the labels are read over all time (Data.history), so one older than the rows
        still holds (2026-11-24)."""
        from unittest import mock
        old = ev("l1", "2026-10-01T10:00Z", "of.issue_labelled", None, {"issue_id": "x", "label": "false_positive"})
        got, real = {}, of_diagnose.diagnose

        def spy(*a, **k):
            got.update(k)
            return real(*a, **k)
        with mock.patch.object(of_studio.Data, "history",
                               lambda self, names, since=None: [old] if tuple(names) == ("of.issue_labelled",) else []), \
                mock.patch.object(of_diagnose, "diagnose", spy):
            self.data()
        self.assertEqual(got["label_rows"], [old])

    def test_an_organization_joined_through_a_server_only_is_left_out(self):
        """2026-11-20, of_platform: an enrollment writes an organization with server: and no path:, and the agent host's
        listener failed every waits refresh on it with KeyError 'path'. Studio skips it, as bin/of's org_registries
        does."""
        import tempfile
        d = tempfile.mkdtemp(prefix="of-orgs-")
        self.addCleanup(__import__("shutil").rmtree, d, True)
        f = os.path.join(d, "orgs.yaml")
        with open(f, "w") as fh:
            fh.write("orgs:\n  - name: acme\n    path: acme/org\n    paths: [~/acme/app]\n"
                     "  - name: joined\n    server: https://of.example.org\n")
        self.assertEqual(of_studio.orgs(f), [{"name": "acme", "repo": os.path.join(d, "acme/org"),
                                              "paths": [os.path.expanduser("~/acme/app")]}])

    def test_colleague_sees_only_their_unit(self):
        rows = judged(MeasuresTest().rows())      # e6 is an ask from k8s_keeper, owned by the colleague
        d = self.data(rows, unit="colleague")
        self.assertEqual(set(d.model["positions"]), {"colleague", "k8s_keeper"})
        self.assertEqual(set(d.model["systems"]), {"k8s"})
        self.assertEqual([x["position"] for x in d.attention], ["k8s_keeper"])
        html = of_studio.render("inbox", d) + of_studio.render("coverage", d)
        for other in ("bot_search", "bot_operator", "data_keeper"):   # the founder's own positions stay out
            self.assertNotIn(other, html)

    def test_founder_sees_delegated_unit_as_one_row(self):
        d = self.data(judged(MeasuresTest().rows()))
        self.assertNotIn("k8s_keeper", [x["position"] for x in d.attention])   # the colleague answers it
        self.assertEqual([u["owner"] for u in d.rollup], ["colleague"])
        self.assertEqual(d.rollup[0]["waiting_on_owner"], 1)
        self.assertIn("delegated unit", of_studio.render("owner", d))

    def test_loop_issues_go_to_the_doers(self):
        d = self.data()
        cat = of_diagnose.catalogue()
        i = of_diagnose.issue(cat, "chatty", ["w1"], {"work": "w1"}, "run it on offline first")
        i.update(decider="doer", decider_position="bot_search")
        d.diagnosis = {"issues": [i], "rules": [], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertIn("1 loop issue for the works' doers (bot_search; the pulse nudges them): run it on offline first", html)
        self.assertNotIn("None with a known gain", html.split("loop issue")[1])

    def test_coverage_shows_lifecycle_and_external_keepers(self):
        doc = dict(DOC, systems=dict(DOC["systems"], old={"kind": "target", "lifecycle": "retired"},
                                     dana={"kind": "target", "governed_by": "external:dana"}))
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now, d.rows, d.unit = ["acme"], "acme", of_model.epoch("2026-11-05T00:00Z"), [], None
        d.a, d.b = d.now - 7 * 86400, d.now
        d.compute(of_model.build(doc, [], at=d.now, org="acme", rev="x", window_h=168), None)
        html = of_studio.render("coverage", d)
        self.assertIn('old<span class="sub">retired</span></th>', html)       # next to the name
        self.assertIn("kept by dana (external)", html)

    def test_unit_viewer_must_name_an_owner(self):
        self.assertEqual(of_studio.handle("GET", "/studio/", None, {"scope": "unit"})[0], 403)

    def test_views_render_without_inline_styles_or_scripts(self):
        d = self.data(MeasuresTest().rows())
        for view in ("inbox", "owner", "coverage", "structure", "waits"):
            st, ct, body = of_studio.handle("GET", f"/studio/{view}", "org=acme", {"tenant": True}, page=d)
            self.assertEqual(st, 200)
            html = body.decode()
            self.assertNotIn("<script", html)
            self.assertIsNone(re.search(r'\sstyle="', html), view)

    def test_inbox_lists_open_ask_and_declared_wait(self):
        d = self.data(judged(MeasuresTest().rows()))
        html = of_studio.render("inbox", d)
        self.assertIn("merge?", html)       # the open ask e5
        self.assertIn("bot_search", html)   # declared waiting_on: owner
        self.assertLess(html.index("Waiting on you"), html.index("Stalled"))
        self.assertLess(html.index("Stalled"), html.index("Waiting on someone else"))

    def test_all_organizations_inbox(self):
        d1 = self.data(MeasuresTest().rows())
        d2 = self.data()
        d2.org = "other"
        for x in d2.attention:
            x["org"] = "other"
        all_ = of_studio.AllData([d1, d2])
        html = of_studio.render("inbox", all_)
        self.assertIn("<th>Org</th>", html)
        self.assertIn("all organizations", html)
        self.assertEqual(len(all_.attention), len(d1.attention) + len(d2.attention))

    def test_issues_in_inbox_and_critical_on_top(self):
        d = self.data()
        crit = of_diagnose.issue(of_diagnose.catalogue(), "fragmented-ownership", ["k8s"], {}, "runtime write to k8s by bot_operator",
                                 critical=True, part="runtime")
        d.diagnosis = {"issues": [crit] + d.diagnosis["issues"], "rules": d.diagnosis["rules"], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertLess(html.index("Critical"), html.index("Waiting on you"))
        self.assertIn("runtime write to k8s", html)
        self.assertIn("blocked", html)          # the rules' status line

    def test_structure_keeper_issues_leave_the_founders_block(self):
        d = self.data()
        cat = of_diagnose.catalogue()
        unm = dict(of_diagnose.issue(cat, "orphan-work", ["(unmapped)"], {}, "30% of PRs unmapped", part="unmapped"),
                   decider_position="acme_org")
        own = of_diagnose.issue(cat, "orphan-work", ["lonely"], {}, "9 PRs on lonely without keeper", part="keeperless")
        d.diagnosis = {"issues": [own, unm], "rules": [], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertIn("routed to acme_org", html)
        self.assertLess(html.index("9 PRs on lonely"), html.index("routed to acme_org"))
        self.assertNotIn("<td class=\"text\">30% of PRs unmapped", html)

    def test_inbox_groups_ranked_and_risks(self):
        d = self.data()
        cat = of_diagnose.catalogue()
        ranked = of_diagnose.issue(cat, "owner-relay", ["a", "b"], {}, "relay a to b", delta_m=3.0)
        risk_hi = of_diagnose.issue(cat, "orphan-work", ["lonely"], {}, "lonely has no keeper", part="keeperless")
        risk_lo = of_diagnose.issue(cat, "orphan-work", ["(unmapped)"], {}, "unmapped prs", part="unmapped")
        risk_lo["decider"] = "owner"
        items = sorted([risk_lo, ranked, risk_hi], key=of_diagnose.rank_key)
        self.assertEqual([i["summary"] for i in items], ["relay a to b", "lonely has no keeper", "unmapped prs"])
        d.diagnosis = {"issues": items, "rules": [], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertLess(html.index("relay a to b"), html.index("Risks without a ΔT yet"))
        self.assertLess(html.index("Risks without a ΔT yet"), html.index("lonely has no keeper"))

    def test_function_gaps_collapse_into_one_row(self):
        d = self.data()
        cat = of_diagnose.catalogue()
        gaps = [of_diagnose.issue(cat, "function-gap", [f"function:{f}"], {"function": f}, f"No mandate covers {f}")
                for f in ("marketing", "hr", "community")]
        d.diagnosis = {"issues": gaps, "rules": [], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertEqual(html.count("<details>"), 1)
        self.assertIn("function gaps: 3 (marketing, hr, community)", html)
        for g in gaps:
            self.assertIn(f"of issues label {g['issue_id']} false_positive", html)

    def test_unconfirmed_keeper_on_the_card(self):
        d = self.data()
        i = of_diagnose.issue(of_diagnose.catalogue(), "owner-relay", ["a", "b"],
                              {"registry_unconfirmed": True, "unconfirmed": {"a": "merge them?"}}, "relay", delta_m=1.0)
        d.diagnosis = {"issues": [i], "rules": [], "catalogue": "diagnose-v0"}
        html = of_studio.render("inbox", d)
        self.assertIn("registry entry not yet confirmed", html)
        self.assertIn("merge them?", html)
        i["evidence"]["unconfirmed_what"] = ["boundary", "keeper"]
        self.assertIn("boundary, keeper not yet confirmed", of_studio.render("inbox", d))

    def test_escapes_text(self):
        rows = [ev(1, "2026-11-04T10:00Z", "of.agent_question", "s-op", {"questions": [{"question": "<b>x</b>"}]})]
        html = of_studio.render("inbox", self.data(rows))
        self.assertIn("&lt;b&gt;x&lt;/b&gt;", html)

    def test_server_source_is_used(self):
        class Source:
            def __init__(self):
                self.calls = []

            def events(self, org, since_iso=None, names=None):
                self.calls.append((org, names))
                yield {"event_id": "x1", "ts": "2026-11-04 10:00:00.000", "name": "of.agent_question", "session_id": "s-op",
                       "org_id": org, "payload": '{"questions": [{"question": "deploy?"}]}', "harness_name": "claude-code"}
        src = Source()
        d = of_studio.Data.__new__(of_studio.Data)
        rows = [of_studio._normalize(r) for r in src.events("acme")]
        self.assertEqual(rows[0]["payload"]["questions"][0]["question"], "deploy?")
        self.assertEqual(rows[0]["harness"], "claude-code")
        self.assertEqual(rows[0]["org"], "acme")
        self.assertEqual(rows[0]["ts"], "2026-11-04T10:00:00.000Z")
        self.assertEqual(of_model.epoch(rows[0]["ts"]), of_model.epoch("2026-11-04T10:00Z"))

    def test_no_registry_is_503_not_500(self):
        old = os.environ.get("OF_ORGS")
        os.environ["OF_ORGS"] = "/nonexistent/orgs.yaml"
        try:
            st, ct, body = of_studio.handle("GET", "/studio/", None, {"tenant": True})
        finally:
            if old is None:
                os.environ.pop("OF_ORGS")
            else:
                os.environ["OF_ORGS"] = old
        self.assertEqual(st, 503)
        self.assertIn(b"Registry not available", body)
        self.assertEqual(of_studio.handle("GET", "/studio/static/studio.css", None, {"tenant": True})[0], 200)

    def test_access_and_routes(self):
        d = self.data()
        self.assertEqual(of_studio.handle("POST", "/studio/", None, {"tenant": True}, page=d)[0], 405)
        self.assertEqual(of_studio.handle("GET", "/studio/", None, {}, page=d)[0], 403)
        self.assertEqual(of_studio.handle("GET", "/studio/nope", None, {"tenant": True}, page=d)[0], 404)
        st, ct, _ = of_studio.handle("GET", "/studio/static/studio.css", None, {"tenant": True}, page=d)
        self.assertEqual((st, ct), (200, "text/css; charset=utf-8"))


class WorksTest(unittest.TestCase):
    NOW = "2026-11-06T12:00Z"

    def setUp(self):
        import tempfile
        self.tmp = tempfile.TemporaryDirectory()
        root = self.tmp.name
        rfc = os.path.join(root, "arb", "docs", "rfc")
        os.makedirs(rfc)
        os.makedirs(os.path.join(root, "arb", ".git"))                        # a main checkout
        os.makedirs(os.path.join(root, "arb-wt", "docs", "rfc"))
        open(os.path.join(root, "arb-wt", ".git"), "w").write("gitdir: x")    # a worktree: skipped
        for slug, head in (("spam-triggers", "# Spam triggers\nStatus: measurement, 2026-10-29\n"),
                           ("old-idea", "# An old idea\nStatus: proposal, 2026-10-01\n"),
                           ("fast-path", "# Hot path\nStatus: built\n")):
            open(os.path.join(rfc, slug + ".md"), "w").write(head)
        open(os.path.join(rfc, "README.md"), "w").write("# index")
        repo = os.path.join(root, "org")
        os.makedirs(os.path.join(repo, "registry", "briefs"))
        brief = lambda n, t: open(os.path.join(repo, "registry", "briefs", n + ".md"), "w").write(t)
        brief("bot_search", "# Brief\n## Current mandate\nOwn docs/rfc/spam-triggers.md: H1-H10.\n")
        brief("bot_operator", "# Brief\n## Read first\n- docs/rfc/fast-path.md\n## Mandate\nRun the bots.\n")
        self.org = {"name": "acme", "repo": repo, "paths": [root]}

    def tearDown(self):
        self.tmp.cleanup()

    def test_derive_and_state(self):
        import of_works
        m = of_model.build(DOC, [], at=self.NOW)
        now = of_model.epoch(self.NOW)
        ws = {w["id"]: w for w in of_works.derive(m, self.org, now)}
        self.assertEqual(sorted(ws), ["arb:fast-path", "arb:old-idea", "arb:spam-triggers"])   # bot_search became the RFC's work
        self.assertEqual((ws["arb:spam-triggers"]["doers"], ws["arb:spam-triggers"]["project"]), (["bot_search"], "bot_search"))
        self.assertEqual(ws["arb:fast-path"]["doers"], [])             # a "Read first" link is reading, not work
        self.assertEqual(ws["arb:spam-triggers"]["title"], "Spam triggers")
        pr = ev(1, "2026-11-05T10:00Z", "of.work_record", None, {"source": "gh", "repo": "o/arb", "number": 7, "author": "vp",
                                                                 "merged_at": "2026-11-05T10:00Z", "head_ref": "claude/x",
                                                                 "title": "unrelated"}, position="bot_search")
        wait = ev(2, "2026-11-06T11:00Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "waiting",
                                                                         "waiting_on": "k8s_keeper"})
        rows = of_works.rows_for(m, [pr, wait], self.org, now)
        got = {w["id"]: w for w in rows}
        self.assertEqual(got["arb:spam-triggers"]["state"], "waiting")   # bot_search declares waiting_on: owner
        self.assertTrue(of_works.waits_on_owner(got["arb:spam-triggers"]))
        self.assertEqual(rows[0]["id"], "arb:spam-triggers")              # works waiting on the owner come first
        self.assertEqual(got["arb:spam-triggers"]["progress_7d"], 1)      # the doer's PR
        self.assertEqual(got["arb:old-idea"]["state"], "proposed")
        self.assertEqual(got["arb:fast-path"]["state"], "quiet")

    def test_registered_works_and_matching(self):
        import of_works
        with open(os.path.join(self.org["repo"], "registry", "works.draft.yaml"), "w") as fh:
            fh.write("draft: {status: 'confirmed by the founder'}\nworks:\n"
                     "  w-spam: {title: Spam, kind: rfc, doc: 'arb:docs/rfc/spam-triggers.md (PR #9)', systems: [bot],\n"
                     "           doers: [bot_operator], draft_state: live, match: {prs: [9], branches: ['claude/spam-*']}}\n"
                     "  w-other: {title: Other, kind: project, doc: 'arb:docs/x.md', systems: [bot], doers: [bot_operator], draft_state: live}\n"
                     "  w-solo: {title: Solo, kind: project, doc: 'arb:docs/y.md', systems: [k8s], doers: [k8s_keeper], draft_state: live}\n"
                     "  w-old: {title: Old, kind: rfc, doc: 'arb:docs/rfc/old-idea.md', systems: [bot], draft_state: parked}\n")
        m = of_model.build(DOC, [], at=self.NOW)
        now = of_model.epoch(self.NOW)
        pr = lambda i, n, branch, pos: ev(i, "2026-11-05T10:00Z", "of.work_record", None, {
            "source": "gh", "repo": "o/arb", "number": n, "author": "vp", "merged_at": "2026-11-05T10:00Z", "head_ref": branch,
            "title": "t"}, position=pos)
        rows = [pr(1, 9, "claude/a", "bot_operator"), pr(2, 10, "claude/spam-h2", "bot_operator"),
                pr(3, 11, "claude/b", "bot_operator"), pr(4, 12, "claude/c", "k8s_keeper")]
        got = {w["id"]: w for w in of_works.rows_for(m, rows, self.org, now)}
        self.assertEqual(sorted(got), ["w-old", "w-other", "w-solo", "w-spam"])     # the list replaces the derived works
        self.assertEqual([p["number"] for p in got["w-spam"]["prs"]], [9, 10])     # by number and by branch
        self.assertEqual(got["w-other"]["prs"], [])                                # #11: bot_operator has two open works
        self.assertEqual(got["w-other"]["ambiguous_doers"], ["bot_operator"])

        self.assertEqual([p["number"] for p in got["w-solo"]["prs"]], [12])        # a doer with one open work
        self.assertEqual(got["w-old"]["state"], "parked")
        self.assertEqual(got["w-spam"]["doc"], {"repo": "arb", "path": "docs/rfc/spam-triggers.md"})
        # a merged PR's changed paths against match.paths
        with open(os.path.join(self.org["repo"], "registry", "works.draft.yaml"), "a") as fh:
            fh.write("  w-paths: {title: P, kind: migration, doc: 'arb:docs/z.md', doers: [], draft_state: live,\n"
                     "            match: {paths: ['arb:k8s/talos/**']}}\n")
        prp = ev(8, "2026-11-05T10:00Z", "of.work_record", None, {"source": "gh", "repo": "o/arb", "number": 13, "author": "vp",
                                                                  "merged_at": "2026-11-05T10:00Z", "head_ref": "claude/q", "title": "t",
                                                                  "paths": ["k8s/talos/nodes/w1.yaml"]}, position="k8s_keeper")
        got = {w["id"]: w for w in of_works.rows_for(m, rows + [prp], self.org, now)}
        self.assertEqual([p["number"] for p in got["w-paths"]["prs"]], [13])
        self.assertNotIn(13, [p["number"] for p in got["w-solo"]["prs"]])    # claimed by the path match, not the doer

    def test_registry_state_done_wins_over_draft_state(self):
        import of_works
        with open(os.path.join(self.org["repo"], "registry", "works.draft.yaml"), "w") as fh:
            fh.write("draft: {status: 'confirmed by the founder'}\nworks:\n"
                     "  w-closed: {title: C, kind: rfc, doc: 'arb:docs/rfc/c.md', systems: [bot], doers: [], state: done, draft_state: live}\n"
                     "  w-held: {title: H, kind: rfc, doc: 'arb:docs/rfc/h.md', systems: [bot], doers: [], state: parked, draft_state: live}\n"
                     "  w-live: {title: L, kind: rfc, doc: 'arb:docs/rfc/l.md', systems: [bot], doers: [], draft_state: live}\n"
                     "  w-drop: {title: D, kind: rfc, doc: 'arb:docs/rfc/d.md', systems: [bot], doers: [], draft_state: parked}\n")
        m = of_model.build(DOC, [], at=self.NOW)
        got = {w["id"]: w for w in of_works.rows_for(m, [], self.org, of_model.epoch(self.NOW))}
        self.assertEqual(got["w-closed"]["state"], "done")       # the keeper's end, whatever the document says
        self.assertEqual(got["w-held"]["state"], "parked")
        self.assertNotIn(got["w-live"]["state"], ("done", "parked"))
        self.assertEqual(got["w-drop"]["state"], "parked")       # a parked document still parks the work

    def test_record_works_and_open_prs(self):
        import of_works
        with open(os.path.join(self.org["repo"], "registry", "works.draft.yaml"), "w") as fh:
            fh.write("draft: {status: 'confirmed by the founder'}\nworks:\n"
                     "  w-spam: {title: Spam, kind: rfc, doc: 'arb:docs/rfc/spam-triggers.md', systems: [bot],\n"
                     "           doers: [bot_operator], draft_state: live, match: {branches: ['claude/spam-*']},\n"
                     "           stages: [{id: h2, title: second}]}\n"
                     "  w-other: {title: Other, kind: project, doc: 'arb:docs/x.md', systems: [bot], doers: [bot_search], draft_state: live}\n")
        m = of_model.build(DOC, [], at=self.NOW)
        now = of_model.epoch(self.NOW)
        merged = ev(1, "2026-11-01T10:00Z", "of.work_record", None, {
            "source": "gh", "repo": "o/arb", "number": 20, "author": "vp", "merged_at": "2026-11-01T10:00Z",
            "head_ref": "claude/spam-x", "title": "t", "works": ["w-other"]})     # the record's works win over the branch glob
        st = lambda i, n, upd, state, push, review=None, works=("w-spam",), branch="claude/spam-h2": ev(
            i, upd, "of.pr_state", None, {"source": "gh", "repo": "o/arb", "number": n, "author": "vp", "head_ref": branch,
                                          "title": "t", "state": state, "draft": True, "updated_at": upd,
                                          "last_push_at": push, "last_review_at": review, "works": list(works)})
        rows = [merged,
                st(2, 30, "2026-11-04T09:00Z", "open", "2026-11-04T08:00Z"),
                st(3, 30, "2026-11-05T09:00Z", "open", "2026-11-04T08:00Z", review="2026-11-05T09:00Z"),   # newest state of #30
                st(4, 31, "2026-11-03T09:00Z", "open", "2026-11-03T08:00Z"),
                st(5, 31, "2026-11-04T09:00Z", "closed", "2026-11-03T08:00Z")]                           # closed unmerged
        got = {w["id"]: w for w in of_works.rows_for(m, rows, self.org, now)}
        self.assertEqual([p["number"] for p in got["w-other"]["prs"]], [20])
        self.assertEqual(got["w-spam"]["prs"], [])
        self.assertEqual([p["number"] for p in got["w-spam"]["open_prs"]], [30])
        self.assertEqual(got["w-spam"]["last_progress"], of_model.epoch("2026-11-05T09:00Z"))   # the review on the open PR
        self.assertEqual(got["w-spam"]["progress_7d"], 1)
        self.assertEqual(got["w-spam"]["stages"][0]["state"], "moving")                         # its branch names h2

    def test_stages_from_an_rfc(self):
        import of_works
        text = ("# RFC\nStatus: phases 0 and 1 are built; phase 2 in review\n## 1. Summary\n## Phase 0: bench\n## Phase 1: shadow\n"
                "## Phase 2: live\n### 5.1 P1 (marketplace): children\n| ID | Hypothesis |\n|---|---|\n"
                "| H1 (SP1) | siblings rarely land | x |\n| H3 (SP3) | our own storefront. **Closed 2026-10-30** | x |\n"
                "| P1 | a problem row is not a stage |\n")
        st = of_works.stages_from_doc(text, of_works._status_of(text))
        self.assertEqual([x["id"] for x in st], ["phase-0", "phase-1", "phase-2", "p1", "h1", "h3"])
        self.assertEqual([x["done"] for x in st], [True, True, False, False, False, True])
        self.assertEqual(st[5]["title"], "our own storefront. Closed 2026-10-30")
        prs = [{"key": of_works._norm("claude/x-h1-replay docs(rfc): spam triggers, H1 on the burst"), "number": 5}]
        of_works.stage_evidence(st, prs, [{"repo": "arb", "branch": "claude/phase-2-live", "last": 0}])
        self.assertEqual([x["state"] for x in st], ["done", "done", "moving", "not started", "moving", "done"])
        self.assertEqual(of_works.summarize_stages(st), "3 of 6 done · moving: Phase 2, H1")
        self.assertEqual(of_works.stage_label("h4a"), "H4a")
        self.assertEqual((of_works.stage_label("t2-t5"), of_works.stage_label("phase-2")), ("T2-t5", "Phase 2"))
        self.assertEqual(of_works.stage_tokens("t2-t5"), ["t2", "t3", "t4", "t5"])
        self.assertEqual(of_works.stage_tokens("V2-V3"), ["v2", "v3"])
        self.assertEqual((of_works.stage_tokens("4-6"), of_works.stage_tokens("1"), of_works.stage_tokens("s1-bt")), ([], [], ["s1-bt"]))
        reg = [{"id": "t3", "title": "x", "done": False, "source": "registry"}, {"id": "kp", "title": "y", "done": False, "source": "registry"}]
        of_works.stage_evidence(reg, [], [{"repo": "infra", "branch": "claude/t3-node-w4", "last": 0}])
        self.assertEqual([x["state"] for x in reg], ["moving", "open"])

    def test_branch_commits_move_a_work(self):
        import shutil
        import subprocess
        import of_works
        if not shutil.which("git"):
            self.skipTest("no git")
        arb = os.path.join(self.tmp.name, "arb")
        shutil.rmtree(os.path.join(arb, ".git"))
        # no user or system git config reaches the test: the global one signs commits through the founder's
        # 1Password (commit.gpgsign, op-ssh-sign), and a test must never call it (of_platform, 2026-11-07)
        env = {k: v for k, v in os.environ.items() if k not in ("SSH_AUTH_SOCK", "GIT_DIR", "GIT_WORK_TREE")}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t",
                   GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t",
                   GIT_COMMITTER_DATE="2026-11-06T11:00:00+00:00", GIT_AUTHOR_DATE="2026-11-06T11:00:00+00:00")
        git = lambda *a: subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-C", arb, *a],
                                        env=env, capture_output=True, check=True)
        git("init", "-q")
        git("add", "-A")
        git("commit", "-qm", "x")
        git("update-ref", "refs/remotes/origin/claude/ext-work", "HEAD")
        with open(os.path.join(self.org["repo"], "registry", "works.draft.yaml"), "w") as fh:
            fh.write("draft: {status: confirmed}\nworks:\n  w-ext: {title: Ext, kind: rfc, doc: 'arb:docs/rfc/old-idea.md', "
                     "doers: ['external:dana'], draft_state: live, match: {branches: ['claude/ext-*']}}\n")
        m = of_model.build(DOC, [], at=self.NOW)
        w = of_works.rows_for(m, [], self.org, of_model.epoch(self.NOW))[0]
        self.assertEqual([b["branch"] for b in w["branches"]], ["claude/ext-work"])
        self.assertEqual(w["state"], "active")                  # an external doer's branch, no merged PR


    def test_works_has_its_own_help(self):
        """`of works --help` names `of works`, not `of model` (of_docs, 2026-11-11), and runs the same cmd_works."""
        import contextlib
        import io
        from unittest import mock
        import of_studio_cli
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            of_studio_cli.main(["works", "--help"])
        self.assertTrue(out.getvalue().startswith("usage: of works"))
        self.assertNotIn("summary,positions", out.getvalue())
        seen = []
        with mock.patch.object(of_studio_cli, "cmd_works", lambda a: seen.append((a.org, a.all, a.json)) or 0):
            of_studio_cli.main(["works", "--org", "acme", "--all"])
            of_studio_cli.main(["model", "works", "--org", "acme", "--json"])
        self.assertEqual(seen, [("acme", True, False), ("acme", False, True)])


class PromptOriginTest(unittest.TestCase):
    """of.prompt_origin corrections (of db prompt-origins): a cron fire recorded as human is never the owner's word."""

    def rows(self):
        return [prompt(1, "2026-11-06T10:00:00Z", "s-op", "please merge it"),
                prompt(2, "2026-11-06T10:05:00Z", "s-op", "hourly check-in: report status"),
                ev(3, "2026-11-06T19:00:00Z", "of.prompt_origin", None, {"event_id": "e2", "origin": "scheduled"}, source="of")]

    def test_apply_from_rows(self):
        import of_asks
        rows = of_asks.apply_prompt_origins(self.rows())
        self.assertEqual([r["payload"]["origin"] for r in rows], ["human", "scheduled"])   # the correction row dropped

    def test_founder_messages_drop_corrected(self):
        self.assertEqual(len(M.founder_messages(self.rows())), 2)        # uncorrected: the label says founder
        import of_asks
        msgs = M.founder_messages(of_asks.apply_prompt_origins(self.rows()))
        self.assertEqual([m["event_id"] for m in msgs], ["e1"])

    def test_old_prompt_without_origin_still_counts(self):
        r = ev(9, "2026-11-06T10:00:00Z", "of.human_prompt", "s-op", {"text": "x"})
        self.assertTrue(of_model.owner_prompt(r))
        self.assertFalse(of_model.owner_prompt(ev(8, "2026-11-06T10:00:00Z", "of.human_prompt", "s-op", {"origin": "scheduled"})))

    def test_load_events_reads_corrections_outside_the_window(self):
        import json, tempfile, of_store
        with tempfile.TemporaryDirectory() as d:
            conn = of_store.connect(os.path.join(d, "of.db"))
            for r in self.rows():
                conn.execute("INSERT INTO event (event_id, ts, name, session_id, source, payload, record) VALUES (?,?,?,?,?,?,?)",
                             (r["event_id"], r["ts"], r["name"], r["session_id"], r["source"], json.dumps(r["payload"]), "{}"))
            rows = of_model.load_events(conn, since="2026-11-06T09:00:00Z", until="2026-11-06T11:00:00Z",
                                        names=("of.human_prompt",))
            self.assertEqual([r["payload"]["origin"] for r in rows], ["human", "scheduled"])
            self.assertEqual([r["_t"] for r in rows], [of_model.epoch(r["ts"]) for r in rows])   # parsed once
            # the stats count bytes as stored, not characters: the store keeps text outside ASCII as itself
            # (ensure_ascii=False), in more bytes than characters (of_review on PR 606)
            text = json.dumps({"text": "done \u2014 next \u2026"}, ensure_ascii=False)   # a dash and an ellipsis
            conn.execute("INSERT INTO event (event_id, ts, name, session_id, source, payload, record) VALUES (?,?,?,?,?,?,?)",
                         ("u1", "2026-11-06T10:30:00Z", "of.turn_end", "s-op", "hook", text, "{}"))
            stats = {}
            got = of_model.load_events(conn, since="2026-11-06T09:00:00Z", until="2026-11-06T11:00:00Z",
                                       names=("of.turn_end",), stats=stats)
            self.assertEqual(got[0]["payload"], {"text": "done \u2014 next \u2026"})
            self.assertEqual(stats["of.turn_end"], [1, len(text.encode("utf-8"))])
            self.assertGreater(len(text.encode("utf-8")), len(text))
            conn.close()

    def test_a_row_time_is_parsed_once(self):
        # load_events keeps each row's time in _t; t_of and in_window read it, and parse ts only on a row without it
        a, b = of_model.epoch("2026-11-06T09:00Z"), of_model.epoch("2026-11-06T11:00Z")
        loaded = {"ts": "2026-11-06T08:00Z", "_t": of_model.epoch("2026-11-06T10:00Z")}
        bare = {"ts": "2026-11-06T10:00Z"}
        self.assertEqual((of_model.t_of(loaded), of_model.t_of(bare)), (a + 3600, a + 3600))
        self.assertTrue(of_model.in_window(loaded, a, b))
        self.assertTrue(of_model.in_window(bare, a, b))
        self.assertFalse(of_model.in_window({"ts": "2026-11-06T08:00Z"}, a, b))
        self.assertIsNone(of_model.t_of({}))
        self.assertFalse(of_model.in_window({}, a, b))


class MessageSplitTest(unittest.TestCase):
    def test_incident_topics(self):
        asks = [{"event_id": "q-0000aaaa11112222", "text": "Перевыпустить ли сегодня приватный ключ GitHub-приложения?"},
                {"event_id": "q-0000bbbb33334444", "text": "Перезапустить ли раннер бэктестов на новую конфигурацию?" + " " * 200 + "(ключи доступа не меняются)"},
                {"event_id": "q-0000cccc55556666", "text": "Окно на завтра?", "tags": [{"tag": "security_incident"}]}]
        msgs = [ev(1, "2026-11-06T10:00Z", "of.human_prompt", "s", {"text": "Answer from the founder to your question 11112222: да"}),
                ev(2, "2026-11-06T10:01Z", "of.human_prompt", "s", {"text": "Answer from the founder to your question 33334444: да"}),
                ev(3, "2026-11-06T10:02Z", "of.human_prompt", "s", {"text": "Answer from the founder to your question 55556666: да"}),
                ev(4, "2026-11-06T10:03Z", "of.human_prompt", "s", {"text": "Мы же уволили Алексея, проверь доступы"}),
                ev(5, "2026-11-06T10:04Z", "of.human_prompt", "s", {"text": "как у нас дела?"})]
        got = M.incident_topics(msgs, asks)
        self.assertEqual([got[m["event_id"]] for m in msgs], [True, False, True, True, False])

    def test_tool_frame_is_not_the_founder(self):
        rows = [prompt(1, "2026-11-06T10:00Z", "s", "Question from ci_keeper (unit platform, delegated to you; ask 1): ok?"),
                prompt(2, "2026-11-06T10:01Z", "s", "merge it")]
        self.assertEqual([m["event_id"] for m in M.founder_messages(rows)], ["e2"])
        tools = [prompt(3, "2026-11-06T10:02Z", "s", "You hold the position net_keeper. Read the brief and start."),
                 prompt(4, "2026-11-06T10:03Z", "s", "of_capacity moved this session to another account. Read the note."),
                 prompt(5, "2026-11-06T10:04Z", "s", "of_capacity finished moving this session (typed by hand)")]
        self.assertEqual([m["event_id"] for m in M.founder_messages(tools)], ["e5"])

    def test_split_rates(self):
        rv = {"elapsed_h": 12.0, "ended": False, "unit_owner": "boss",
              "rows": [{"metric": "founder.founder_messages_in_unit", "op": "<=", "value": 113}],
              "now": {"founder": {"founder_messages_split": {"to_unit_owner": 8, "to_keepers": 2, "incident": 6, "other": 4,
                                                             "popup_answers": 7, "rule": "inc-v0"}}}}
        x = of_studio.message_split(rv)
        self.assertEqual((x["parts"]["other"]["week"], x["other_above"]), (56, False))
        self.assertIn("within the prediction &lt;= 113", of_studio._split_html(rv, rv["rows"][0]))


class StatusPollTest(unittest.TestCase):
    """sp-v1 on the examples of docs/diagnose.md §7.1."""
    POLLS = ["как тут дела?", "Какой прогресс по миграции?", "Что у нас осталось?", "Как прошла ночь?",
             "Что случилось, пока меня не было?", "Ты уже смержил PR?", "Когда мы будем мигрировать мон?",
             "Сколько ждать очередь?", "На что ты ждёшь моё да?", "Какие ко мне вопросы?", "Чего так долго?",
             "Расскажи, что случилось", "Проанализируй сессии и скажи, какие ко мне вопросы",
             "Узнай у сессии X, всё ли готово", "Привет, я вернулся со спортзала. Как тут дела?", "ну что?"]
    NOT = {"Надо теперь донастроить алерты, что у нас тут осталось": "instruction_with_poll",
           "Делай следующий шаг, ты зачем меня ждешь?": "instruction_with_poll",
           "Какой сейчас статус по лимитам?": "system_status",
           "Мы продолжаем терять логи или нет?": "system_status",
           "Что делает DEFENDER?": None, "Смержи #12 после 14:00": None,
           "Прикол, а что с этим делать?": None}

    def test_polls(self):
        self.assertEqual([t for t in self.POLLS if M.status_poll_label(t) != "status_poll"], [])

    def test_not_polls(self):
        self.assertEqual({t: M.status_poll_label(t) for t in self.NOT}, self.NOT)

    def test_measure_and_labels(self):
        m = of_model.build(DOC, [], at="2026-11-06T12:00Z")
        rows = [prompt(1, "2026-11-05T10:00Z", "s-op", "как тут дела?"),
                prompt(2, "2026-11-05T11:00Z", "s-op", "смержи #12"),
                prompt(3, "2026-11-05T12:00Z", "s-k8s", "Ты уже смержил PR?"),
                prompt(4, "2026-11-05T13:00Z", "s-k8s", "Какой сейчас статус по лимитам?")]
        a, b = of_model.epoch("2026-11-05T00:00Z"), of_model.epoch("2026-11-06T00:00Z")
        r = M.status_polls(m, rows, a, b)
        self.assertEqual((r["polls"], r["owner_messages"], r["share"], r["system_status"]), (2, 4, 0.5, 1))
        self.assertEqual(r["by_position"]["bot_operator"], {"owner_messages": 2, "polls": 1, "share": 0.5})
        self.assertEqual(M.status_polls(m, rows, a, b, exclude={"k8s_keeper"})["polls"], 1)
        c = M.check_labels(r, {"e1": "status_poll", "e3": "question", "e2": "status_poll"})
        self.assertEqual((c["agree"], c["missed"], c["not_labelled_poll"], c["diff"]), (1, ["e2"], ["e3"], 0))


class EscalationTagTest(unittest.TestCase):
    def test_declared_tag(self):
        self.assertEqual(M.declared_tag({"tags": [{"tag": "window_go:obs", "source": "declared"}]}), "window_go")
        self.assertEqual(M.declared_tag({"tags": [{"tag": "money", "source": "tg-v0"}]}), "untagged")
        self.assertEqual(M.declared_tag({"tags": ["security_incident"]}), "security_incident")
        self.assertEqual(M.declared_tag({}), "untagged")
        fixes = {"33c005a6": "security_incident"}
        self.assertEqual(M.declared_tag({"event_id": "01a1-0000-33c005a6"}, fixes), "security_incident")
        self.assertEqual(M.declared_tag({"event_id": "01a1-0000-33c005a6", "tags": ["money"]}, fixes), "security_incident")
        self.assertEqual(M.declared_tag({"event_id": "01a1-0000-99999999"}, fixes), "untagged")
        self.assertEqual(M.declared_tag({"kind": "blocked:limit"}), "detected")
        self.assertEqual(M.declared_tag({"kind": "question (heuristic)"}), "detected")
        esc = {"kind": "question (declared)", "source": "escalated",
               "text": "[escalated from platform_owner: prod_change{affects:[net]}] 890025ce: file the report"}
        self.assertEqual(M.declared_tag(esc), "prod_change")
        self.assertEqual(M.declared_tag(dict(esc, text="[escalated: issue.severity >= high in unit platform] x")), "issue.severity")


class ChangePredictionTest(unittest.TestCase):
    def test_works_view_days(self):
        rows = [ev(1, "2026-11-13T14:00Z", "of.studio_viewed", None, {"view": "works"}),
                ev(2, "2026-11-13T18:00Z", "of.studio_viewed", None, {"view": "works"}),
                ev(3, "2026-11-14T09:00Z", "of.studio_viewed", None, {"view": "inbox"}),
                ev(4, "2026-11-15T09:00Z", "of.studio_viewed", None, {"view": "works"})]
        a, b = of_model.epoch("2026-11-13T13:40Z"), of_model.epoch("2026-11-20T13:40Z")
        self.assertEqual(of_studio.works_view_days(rows, a, b), 2)
        self.assertEqual(of_studio.works_view_days(rows, a, b, excluded={"e4"}), 1)            # the record excludes it
        agent = ev(5, "2026-11-16T09:00Z", "of.studio_viewed", None, {"view": "works", "requester": "agent:of_platform"})
        self.assertEqual(of_studio.works_view_days(rows + [agent], a, b), 2)                   # an agent's link

    def test_card(self):
        cr = {"file": "/r/org/reports/predictions/works-screen.yaml", "doc": {"review": "2026-11-20", "change": "Works v0"},
              "review_window": ["2026-11-13T13:40Z", "2026-11-20T13:40Z"], "opened": False, "ended": False,
              "rows": [{"metric": "judged_scope.share", "op": "<=", "value": 0.034, "baseline": 0.068, "baseline_ours": 0.068,
                        "observed": 0.061, "verdict": None, "why": "w"}],
              "precondition": {"metric": "works_view_days", "op": ">=", "value": 4}, "view_days": 0, "precondition_met": False,
              "cur": {"judged_scope": {"polls": 34, "owner_messages": 554, "share": 0.061, "instruction_with_poll": 5,
                                       "system_status": 2, "by_position": {"a": 6}}},
              "base": {"judged_scope": {"polls": 34, "owner_messages": 503, "share": 0.068}},
              "measure": {"name": "status-poll", "version": "sp-v1"}}
        h = of_studio._change_html(cr)
        self.assertIn("0.034", h)
        self.assertIn("not met so far", h)
        self.assertIn("34 of 503 (0.068)", h)


class RuleSurfaceTest(unittest.TestCase):
    """The detection rules are of_field-analyst's (bin/of_diagnose_rules.py); they read the model only through
    of_model.RULE_SURFACE. Changing a pinned parameter list here needs a note to of_field-analyst first."""

    PINNED = {"epoch": "(ts)", "t_of": "(row)", "iso": "(sec)", "in_window": "(row, a, b)", "is_received": "(r)",
              "received_labels": "(r)", "owner_prompt": "(row)", "session_index": "(positions)",
              "position_of": "(row, positions, sessions)", "session_positions": "(model, rows)",
              "message_senders": "(model, rows, a, b, slack_s=5.0)", "structure_keeper": "(model)",
              "overlay": "(model, max_systems=None)", "pr_key": "(pl)", "pr_attribution": "(events, positions, sessions)",
              "founder_messages": "(rows)", "message_categories": "(row)", "asks_of": "(model, rows, who='founder')",
              "little": "(asks, a, b)", "owner_measures": "(model, rows, a, b, who='founder')",
              "inbound_queues": "(model, rows, a, b, old_after_s=None)",
              "issue": "(cat, name, affected, evidence, summary, delta_m=0.0, critical=False, part=None, key=None)",
              "issue_id": "(rule, affected)", "spec_part": "(spec, key, part, default=None)", "loops": "(model)",
              "area_of": "(path, depth=3, repos=())", "context_matches": "(field, part, prose=False)"}
    CONSTANTS = ("HUMAN", "BOT_AUTHOR", "MANAGEMENT_FUNCTIONS", "CONTEXT_NAME")

    def test_surface_is_pinned(self):
        import inspect
        self.assertEqual(set(of_model.RULE_SURFACE), set(self.PINNED) | set(self.CONSTANTS))
        for n, sig in self.PINNED.items():
            self.assertEqual(str(inspect.signature(getattr(of_model, n))), sig, n)
        for n in self.CONSTANTS:
            self.assertTrue(hasattr(of_model, n), n)

    def test_context_parts_match_as_registry_check_matches_them(self):
        # one matcher for of registry check and the loop rules: of_loop's, re-exported (of_field-analyst, 2026-11-12)
        import of_loop
        self.assertIs(of_model.context_matches, of_loop.context_matches)
        self.assertIs(of_model.CONTEXT_NAME, of_loop.CONTEXT_NAME)
        part = {"name": "rival_ordering", "what": "a third party's ordering rule"}
        self.assertTrue(of_model.context_matches("rival_ordering", part))
        self.assertTrue(of_model.context_matches("faster wins under the third party's ordering rule", part, prose=True))
        self.assertFalse(of_model.context_matches("latency_p50_ms", part))

    def test_rules_read_only_the_surface(self):
        import ast
        path = os.path.join(os.path.dirname(__file__), "..", "bin", "of_diagnose_rules.py")
        tree = ast.parse(open(path).read())
        stdlib = getattr(sys, "stdlib_module_names", {"collections", "os", "re", "math", "statistics", "itertools"})
        surface = set(of_model.RULE_SURFACE)
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for a in node.names:
                    self.assertTrue(a.name == "of_model" or a.name.split(".")[0] in stdlib, a.name)
            elif isinstance(node, ast.ImportFrom):
                self.assertTrue(node.module == "of_model" or (node.module or "").split(".")[0] in stdlib, node.module)
                if node.module == "of_model":
                    self.assertLessEqual({a.name for a in node.names}, surface)
            elif isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id == "of_model":
                self.assertIn(node.attr, surface)

    def test_the_run_reads_every_rule(self):
        import of_diagnose_rules
        self.assertIs(of_diagnose.RULES, of_diagnose_rules.RULES)
        self.assertLessEqual(set(of_diagnose.RULES), set(of_diagnose.catalogue()["rules"]))


class PageCacheTest(unittest.TestCase):
    """of-server serves pages computed beforehand (docs/studio.md 5.1a): the first page in well under 2 s."""

    def setUp(self):
        import tempfile
        self.dir = tempfile.mkdtemp()
        self.orig = (of_studio._pages_dir, of_studio._refresh_in_background, of_studio.Data)
        of_studio._pages_dir = lambda: self.dir
        self.refreshes = []
        of_studio._refresh_in_background = lambda **kw: self.refreshes.append(kw.get("viewer")) or True

    def tearDown(self):
        of_studio._pages_dir, of_studio._refresh_in_background, of_studio.Data = self.orig

    def put(self, org, view, age_s, show_all=False):
        path = of_studio._page_path(org, view, show_all)
        of_studio._write_page(path, f"<footer>Model at x<!--of:age--> · {org} {view}</footer>")
        t = time.time() - age_s
        os.utime(path, (t, t))
        return path

    def test_a_cached_page_is_served_without_computing(self):
        self.put("all", "inbox", 30)
        self.put("acme", "coverage", 30, show_all=True)

        def no_compute(*a, **k):
            raise AssertionError("computed although the page was cached")
        of_studio.Data = no_compute
        t = time.time()
        st, ct, body = of_studio.handle("GET", "/studio/", None, {"tenant": True})
        self.assertLess(time.time() - t, 0.5)
        self.assertEqual((st, body), (200, b"<footer>Model at x \xc2\xb7 all inbox</footer>"))
        st, _, body = of_studio.handle("GET", "/studio/coverage", "org=acme&all=1", {"tenant": True})
        self.assertIn(b"acme coverage", body)
        self.assertEqual(self.refreshes, [])                     # fresh: no refresh
        self.assertEqual(oct(os.stat(of_studio._page_path("all", "inbox")).st_mode & 0o777), "0o600")

    def test_a_stale_page_is_served_with_its_age_and_starts_one_refresh(self):
        self.put("acme", "owner", 3 * 3600)
        body, age = of_studio.cached_page("owner", {"org": "acme"})
        self.assertGreater(age, of_studio.PAGE_STALE_S)
        self.assertIn(b"computed 3 h ago, a newer one is being computed", body)
        self.assertEqual(self.refreshes, [True])                 # a viewer's: at once

    def test_the_listener_renders_at_most_every_30_minutes(self):
        from unittest import mock
        of_studio._refresh_in_background = self.orig[1]
        quiet = mock.patch("os.getloadavg", return_value=(0.5, 0.5, 0.5))   # the test machine's own load reads nothing
        quiet.start()                                                         # (of_review on PR 603: at 34.7 on 10 cores
        self.addCleanup(quiet.stop)                                           # the due render waited)
        of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"), f"{time.time() - 600:.0f} 300.0 60.0\n")
        with mock.patch("subprocess.Popen") as popen:
            self.assertFalse(of_studio._refresh_in_background())             # the listener's tick: rendered 10 min ago
            popen.assert_not_called()
            self.assertTrue(of_studio._refresh_in_background(viewer=True))    # a viewer met a stale page
            popen.assert_called_once()
        os.remove(os.path.join(of_studio._pages_dir(), ".refresh"))
        of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"),
                              f"{time.time() - of_studio.PERIODIC_RENDER_S - 1:.0f} 300.0 60.0\n")
        with mock.patch("subprocess.Popen") as popen:
            self.assertTrue(of_studio._refresh_in_background())              # due
        # the registry moved after the last render began: at once, whatever the spacing
        os.remove(os.path.join(of_studio._pages_dir(), ".refresh"))
        of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"), f"{time.time() - 600:.0f} 300.0 60.0\n")
        self.assertEqual(of_studio.last_render(started=True), of_studio.last_render() - 300.0)
        with mock.patch.object(of_studio, "registry_moved_since", return_value=["acme"]) as moved, \
                mock.patch("subprocess.Popen") as popen:
            self.assertTrue(of_studio._refresh_in_background())
            popen.assert_called_once()
        self.assertAlmostEqual(moved.call_args.args[0], of_studio.last_render(started=True))
        # under load a periodic render waits, at most REFRESH_BUSY_MAX_S after the last one ended; a viewer's does not
        os.remove(os.path.join(of_studio._pages_dir(), ".refresh"))
        of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"),
                              f"{time.time() - of_studio.PERIODIC_RENDER_S - 60:.0f} 300.0 60.0\n")
        with mock.patch("os.getloadavg", return_value=(41.0, 40.0, 30.0)), mock.patch("os.cpu_count", return_value=10), \
                mock.patch("subprocess.Popen") as popen:
            self.assertTrue(of_studio.machine_busy())
            self.assertFalse(of_studio._refresh_in_background())             # load 41 on 10 cores: waits
            popen.assert_not_called()
            of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"),
                                  f"{time.time() - of_studio.REFRESH_BUSY_MAX_S - 60:.0f} 300.0 60.0\n")
            self.assertTrue(of_studio._refresh_in_background())              # waited its longest: runs anyway
            popen.assert_called_once()
        self.assertFalse(of_studio.machine_busy(load=19.0, cores=10))
        self.assertEqual(of_studio.RENDERS_DUE_S, 3600 + 600 + 3600 + 60)
        os.remove(os.path.join(of_studio._pages_dir(), ".refresh"))
        of_studio._write_page(os.path.join(of_studio._pages_dir(), ".rendered"), f"{time.time() - 600:.0f} 300.0 60.0\n")
        age = of_studio.page_cache_age()
        self.assertEqual((age["name"], age["owner"], age["lag_ok_s"]), ("studio.pages", "of_studio", of_studio.PAGE_CACHE_LAG_OK_S))
        self.assertGreaterEqual(age["age_s"], 590)

    def test_a_registry_commit_or_edit_moves_it(self):
        import subprocess
        import tempfile
        repo = tempfile.mkdtemp()
        git = ["git", "-C", repo, "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(git[:3] + ["init", "-q"], check=True)
        os.makedirs(os.path.join(repo, "registry"))
        with open(os.path.join(repo, of_studio.REGISTRY_FILE), "w") as fh:
            fh.write("positions: []\n")
        subprocess.run(git + ["add", "."], check=True)
        subprocess.run(git + ["commit", "-q", "-m", "r"], check=True)
        orgs_file = os.path.join(repo, "orgs.yaml")
        with open(orgs_file, "w") as fh:
            fh.write(f"orgs:\n  - name: acme\n    path: {repo}\n    paths: [{repo}]\n")
        self.assertEqual(of_studio.registry_moved_since(time.time() - 3600, orgs_file), ["acme"])
        self.assertEqual(of_studio.registry_moved_since(time.time() + 5, orgs_file), [])

    def test_one_render_at_a_time(self):
        held = of_studio._render_lock()
        self.assertIsNotNone(held)
        try:
            self.assertEqual(of_studio.render_cache(orgs_file="/nonexistent"), "another render is running: nothing done")
            of_studio._refresh_in_background = self.orig[1]
            self.assertFalse(of_studio._refresh_in_background())        # nothing spawned beside a running render
        finally:
            held.close()
        again = of_studio._render_lock()                                 # released with the file
        self.assertIsNotNone(again)
        again.close()

    def test_one_organization_failing_never_stops_the_others(self):
        from unittest import mock

        def data(org, **kw):
            raise AttributeError("module 'of_events' has no attribute 'default_prefix'")
        of_studio.Data = data
        logged = []
        with mock.patch.object(of_studio, "orgs", return_value=[{"name": "acme"}, {"name": "beta"}]):
            out = of_studio.render_cache(orgs_file="/nonexistent", log=logged.append)
        self.assertIn("0 pages for 0 organizations", out)
        self.assertRegex(out, r"peak \d+ MiB\)$")                              # where the memory goes (2026-11-23)
        self.assertRegex(logged[0], r"^window: (\d+|not) rows read in \d+ s, peak \d+ MiB(; most payload: .*)?$")
        logged = logged[1:]
        self.assertEqual([m.split(":")[0] for m in logged], ["acme", "beta"])
        self.assertIn("AttributeError: module 'of_events'", logged[0])          # its traceback, for the reader of the log

    def test_a_render_is_bounded_by_cpu_and_by_a_hang(self):
        """2026-11-17: 1200 s of wall time stopped renders the load starved while they still worked. The kernel now stops
        a render after REFRESH_CPU_S of CPU, under any lower hard CPU limit; after REFRESH_MAX_S of wall time a thread
        writes every thread's stack and ends it. 2026-11-18: faulthandler, which did that before, walked the frames from
        C with no lock ("<invalid frame>" in a dump; the same walk crashed a process on Python 3.15.2, of_server's msg
        01a1f112-a648), so the stacks come from Python, and SIGALRM ends a render whose C code holds the lock."""
        import resource
        import signal
        import subprocess
        from unittest import mock
        import of_studio_cli
        log = object()
        for hard, soft in ((resource.RLIM_INFINITY, of_studio.REFRESH_CPU_S), (60, 60)):
            seen = []
            with mock.patch.object(os, "nice", lambda n: seen.append(("nice", n))), \
                    mock.patch.object(resource, "getrlimit", lambda r: (resource.RLIM_INFINITY, hard)), \
                    mock.patch.object(resource, "setrlimit", lambda r, v: seen.append(("cpu", r, v))), \
                    mock.patch.object(of_studio_cli, "_watch_render", lambda t, out: seen.append(("wall", t, out))):
                of_studio_cli.bound_render(log)
            self.assertEqual(seen, [("nice", of_studio.REFRESH_NICE), ("cpu", resource.RLIMIT_CPU, (soft, hard)),
                                    ("wall", of_studio.REFRESH_MAX_S, log)])
        here = os.path.dirname(os.path.abspath(of_studio_cli.__file__))

        def child(body, wall=1, stuck=60):
            code = ("import sys, time; sys.path.insert(0, sys.argv[1]); import of_studio, of_studio_cli; "
                    f"of_studio.REFRESH_MAX_S = {wall}; of_studio.REFRESH_STUCK_S = {stuck}; "
                    "of_studio_cli.bound_render(); " + body)
            return subprocess.run([sys.executable, "-c", code, here], capture_output=True, text=True, timeout=25)
        # a main thread asleep, and one busy in Python: its stack in the output, the process ended; the alarm set
        for body in ("time.sleep(30)", "import json\nwhile True: json.loads('[' * 50 + ']' * 50)"):
            r = child(body)
            self.assertEqual(r.returncode, 1, r.stderr)
            self.assertIn("Timeout (0:00:01)! The render is stopped.", r.stderr)
            self.assertIn("<module>", r.stderr)
            self.assertNotIn("render-watchdog", r.stderr)            # its own thread is left out
        self.assertIn(child("import signal; left = signal.alarm(0); print(left)").stdout.strip(), ("60", "61"))
        # a main thread whose C code holds the interpreter's lock: the watchdog never runs, SIGALRM ends it (3 s of
        # wall before the watchdog, so a loaded machine still enters the C call first)
        r = child("import re; re.match(r'(a+)+$', 'a' * 40 + 'b')", wall=3, stuck=1)
        self.assertEqual(r.returncode, -signal.SIGALRM)
        self.assertNotIn("Timeout", r.stderr)
        self.assertGreater(of_studio.REFRESH_CPU_S, 3 * 267)              # the most CPU a logged render used
        self.assertGreater(of_studio.REFRESH_MAX_S, of_studio.REFRESH_CPU_S)

    def test_what_the_cache_does_not_hold(self):
        self.put("acme", "works", 10)
        self.assertIsNone(of_studio.cached_page("works", {"org": "acme", "w": "rfc-1"}))   # a work's card
        self.assertIsNone(of_studio.cached_page("inbox", {"org": "acme", "all": "1"}))
        self.assertIsNone(of_studio.cached_page("waits", {"org": "acme"}))                 # not written yet


class NamesTest(unittest.TestCase):
    """A function defined twice at the top of a module silently replaces the first, and every caller of the first then
    gets the second (2026-11-16: a loop card's helper took the name of the Waits tab's and of the inbox's)."""
    FILES = ("of_studio", "of_studio_cli", "of_model", "of_measures", "of_works", "of_loops", "of_studio_health",
             "of_studio_views", "of_diagnose")

    def test_no_top_level_name_is_defined_twice(self):
        import ast
        import collections
        for f in self.FILES:
            path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "bin", f + ".py")
            with open(path, encoding="utf-8") as fh:
                body = ast.parse(fh.read()).body
            n = collections.Counter(x.name for x in body if isinstance(x, (ast.FunctionDef, ast.ClassDef)))
            self.assertEqual({k: v for k, v in n.items() if v > 1}, {}, f)


class LoopTest(unittest.TestCase):
    """RFC 0005: the loop metrics, derived from of.loop_* events, and the loop card."""
    NOW = "2026-11-08T00:00Z"
    SPEC = {"target": {"metric": "day pass USD", "money": "USD per day", "stake": "about 65 USD a day",
                       "observed_at": "the day pass replay"},
            "measures": [{"name": "rows_differing", "observed_at": "the oracle diff", "to_money": "0 rows: no lost candidate"}],
            "ladder": [{"rung": "oracle", "cost": "0", "latency": "1 min", "accept": "0 differing rows"},
                       {"rung": "offline", "latency": "5 min"}, {"rung": "day_pass", "cost": "6 runner-h", "latency": "4 h"},
                       {"rung": "shadow", "latency": "1 day"}, {"rung": "all_sites"}],
            "checkpoint_days": 3, "wip_arms": 1}

    def ev(self, i, ts, name, pl):
        return ev(f"l{i}", ts, name, None, dict(pl, work="w1"), source="of")

    def rows(self):
        h = lambda i, ts, hid, voi, rh, **kw: self.ev(i, ts, "of.loop_hypothesis",
                                                    dict({"id": hid, "change": hid, "voi": voi, "cost": {"rung": "day_pass", "runner_h": rh}}, **kw))
        run = lambda i, ts, hid, rung, value=None, **kw: self.ev(i, ts, "of.loop_run", dict({"hypothesis": hid, "rung": rung, "value": value}, **kw))
        dec = lambda i, ts, hid, d: self.ev(i, ts, "of.loop_decision", {"hypothesis": hid, "decision": d})
        return [h(1, "2026-11-02T00:00Z", "h1", "high", 6), h(2, "2026-11-02T01:00Z", "h2", "low", 6),
                h(3, "2026-11-02T02:00Z", "h3", "high", 1), h(4, "2026-11-02T03:00Z", "h4", "med", 6),
                run(10, "2026-11-02T06:00Z", "h1", "offline", queued_at="2026-11-02T04:00Z", started_at="2026-11-02T05:00Z",
                    metric="rows_differing", value=0, runner_h=0),
                run(11, "2026-11-03T00:00Z", "h1", "day_pass", 211.7, started_at="2026-11-02T20:00Z", runner_h=6),
                dec(12, "2026-11-03T01:00Z", "h1", "keep"),
                run(13, "2026-11-04T00:00Z", "h2", "day_pass", 325.8, runner_h=6), dec(14, "2026-11-04T01:00Z", "h2", "keep"),
                run(15, "2026-11-05T00:00Z", "h4", "day_pass", 326.0, runner_h=6), dec(16, "2026-11-05T01:00Z", "h4", "drop"),
                run(17, "2026-11-06T00:00Z", "h4", "day_pass", 326.2, runner_h=6),
                run(18, "2026-11-07T00:00Z", "h4", "day_pass", 326.4, runner_h=6),
                self.ev(19, "2026-11-07T01:00Z", "of.loop_hypothesis", {"id": "h5", "change": "faster", "voi": "low",
                                                                        "predict": "latency_p50_ms down 10%",
                                                                        "cost": {"rung": "gate", "runner_h": 1}}),
                run(20, "2026-11-07T02:00Z", "h5", "gate", 41, metric="latency_p50_ms"),
                run(21, "2026-11-07T03:00Z", "h5", "gate", 38, metric="latency_p50_ms"),
                run(22, "2026-11-07T04:00Z", "h5", "gate", 35, metric="latency_p50_ms"),
                ev("l30", "2026-11-07T00:00Z", "of.loop_run", None, {"work": "other", "rung": "day_pass", "value": 1}, source="of")]

    def card(self, rows=None, spec=None, resolve=None):
        import of_loops
        return of_loops.project("w1", spec or self.SPEC, self.rows() if rows is None else rows, of_model.epoch(self.NOW),
                                resolve=resolve)

    def test_metrics_are_derived_from_the_events(self):
        c = self.card()
        rung = {x["rung"]: x for x in c["ladder"]}
        self.assertEqual([x["rung"] for x in c["ladder"]], ["oracle", "offline", "day_pass", "shadow", "all_sites", "gate"])
        self.assertFalse(rung["gate"]["declared"])                         # a rung the ladder does not name still shows
        self.assertEqual((rung["offline"]["cycle_time_h"], rung["offline"]["wait_share"]), (2.0, 0.5))
        self.assertEqual(rung["day_pass"]["runs"], 5)
        self.assertEqual(c["highest"]["rung"], "day_pass")
        self.assertTrue(c["checkpoint"]["overdue"])                        # no shadow in 6 days, due every 3
        self.assertIsNone(c["checkpoint"]["last"])
        self.assertIsNone(c["time_to_first_money_days"])
        self.assertEqual((c["kept"], c["decided"], c["hit_rate"]), (2, 3, 0.667))
        self.assertEqual([p[1] for p in c["curve"]], [211.7, 325.8, 326.0, 326.2, 326.4])   # other works and metrics left out
        self.assertTrue(c["plateau"]["flat"])                              # 3 cycles under 1% each
        self.assertEqual(c["drift"], ["latency_p50_ms"])                   # the latest runs: no price in money
        self.assertEqual(c["cost_week"]["runner_h"], 30.0)
        self.assertEqual((c["cost_week"]["usd"], c["cost_week"]["runs_without_usd"]), (None, 9))   # nothing priced yet
        cost = lambda i, run, usd: self.ev(i, "2026-11-07T06:00Z", "of.loop_cost", {"run": run, "usd": usd, "fresh_tokens": 1000})
        c2 = self.card(self.rows() + [cost(50, "el17", 4.5), cost(51, "el18", 3.0), cost(52, "el20", None)])
        self.assertEqual((c2["cost_week"]["usd"], c2["cost_week"]["runs_without_usd"], c2["cost_week"]["tokens"]), (7.5, 7, 3000.0))
        self.assertEqual(c2["cost_week"]["usd_per_kept_cycle"], 3.75)   # h1 and h2 kept this week
        self.assertEqual([h["id"] for h in c["register"]["open"]], ["h3"])  # h5 is in test
        self.assertEqual({k: c["wip"][k] for k in ("testing", "limit", "over")}, {"testing": 1, "limit": 1, "over": False})
        self.assertIsNone(rung["day_pass"]["wait_share"])                  # no run there has a queue time
        self.assertEqual(rung["day_pass"]["wait_note"], "not observed (5 runs without a queue time)")

    def test_the_wait_is_read_only_from_a_queue_time(self):
        """A rung's wait share comes only from runs with queued_at; the previous run's end or the hypothesis's filing is
        no queue time (of_architect's hand-over 0985ab73: a user organization's loop with no queued_at showed 82 to 94%
        waiting, its analysis and reviews between runs)."""
        import of_studio
        run = lambda i, ts, hid, **kw: self.ev(i, ts, "of.loop_run", dict({"hypothesis": hid, "rung": "offline"}, **kw))
        hyp = self.ev(1, "2026-11-02T00:00Z", "of.loop_hypothesis", {"id": "h1", "change": "x"})
        bare = [hyp, run(2, "2026-11-02T10:00Z", "h1", started_at="2026-11-02T09:00Z"),
                run(3, "2026-11-03T10:00Z", "h1", started_at="2026-11-03T09:00Z")]
        x = {r["rung"]: r for r in self.card(bare)["ladder"]}["offline"]
        self.assertEqual((x["wait_share"], x["wait_runs"], x["wait_unobserved"]), (None, 0, 2))   # was 0.95 and 0.96
        self.assertEqual(x["wait_note"], "not observed (2 runs without a queue time)")
        self.assertIn("not observed (2 runs without a queue time)", of_studio._wait_cell(x))
        some = bare + [run(4, "2026-11-04T10:00Z", "h1", queued_at="2026-11-04T08:00Z", started_at="2026-11-04T09:00Z")]
        x = {r["rung"]: r for r in self.card(some)["ladder"]}["offline"]
        self.assertEqual((x["wait_share"], x["wait_runs"], x["wait_unobserved"], x["wait_note"]), (0.5, 1, 2, None))
        self.assertEqual(of_studio._wait_cell(x), '50% <span class="sub">(1 with a queue time, 2 without)</span>')
        one = {r["rung"]: r for r in self.card(bare[:2])["ladder"]}["offline"]
        self.assertEqual(one["wait_note"], "not observed (1 run without a queue time)")

    def test_wip_is_counted_per_cell_and_per_rung(self):
        """With cells, wip_arms counts per cell; as a map, per rung (the rung of the latest run, else the cost's); the
        rule reads metrics.wip_groups, each with its limit (of_architect's hand-overs c4ef8758 and 0985ab73: six
        hypotheses over four cells, none above its limit of three, were read as over)."""
        import of_studio
        spec = dict(self.SPEC, wip_arms=3, cells={"a": "p1", "b": "p2", "c": "p3", "d": "p4"})
        h = lambda i, hid, cell, rung="day_pass": self.ev(i, f"2026-11-02T0{i}:00Z", "of.loop_hypothesis",
                                                       {"id": hid, "change": hid, "cell": cell, "cost": {"rung": rung}})
        run = lambda i, ts, hid, rung: self.ev(i, ts, "of.loop_run", {"hypothesis": hid, "rung": rung})
        six = [h(1, "h1", "a"), h(2, "h2", "a"), h(3, "h3", "b"), h(4, "h4", "c"), h(5, "h5", "d"), h(6, "h6", "d")]
        rows = six + [run(10 + i, f"2026-11-03T0{i}:00Z", f"h{i}", "offline") for i in range(1, 7)]
        c = self.card(rows, spec)
        self.assertEqual((c["wip"]["testing"], c["wip"]["over"]), (6, False))
        self.assertEqual([(g["cell"], g["testing"], g["limit"]) for g in c["wip"]["groups"]],
                         [("a", 2, 3), ("b", 1, 3), ("c", 1, 3), ("d", 2, 3)])
        self.assertIn("cell a: 2 of 3", of_studio._wip_line(c["wip"]))
        lp = of_model.loops(of_model.build(dict(DOC, works={"w1": {"title": "S", "owner": "colleague", "doers": ["bot_search"],
                                                                   "loop": spec}}), rows, at=self.NOW))["w1"]
        groups = {g["cell"]: g for g in lp["metrics"]["wip_groups"]}
        self.assertEqual(groups["a"]["limit"], 3)
        self.assertEqual(groups["a"]["series"], [(of_model.epoch("2026-11-03T01:00Z"), 1), (of_model.epoch("2026-11-03T02:00Z"), 2)])
        # wip_arms by rung, no cells: a hypothesis moves to the rung of its latest run
        by_rung = dict(self.SPEC, wip_arms={"offline": 1, "day_pass": 2})
        rows2 = six[:3] + [run(20, "2026-11-03T01:00Z", "h1", "offline"), run(21, "2026-11-03T02:00Z", "h2", "offline"),
                           run(22, "2026-11-03T03:00Z", "h3", "day_pass"), run(23, "2026-11-03T04:00Z", "h2", "day_pass")]
        c2 = self.card(rows2, by_rung)
        self.assertEqual([(g["rung"], g["testing"], g["limit"], g["over"]) for g in c2["wip"]["groups"]],
                         [("day_pass", 2, 2, False), ("offline", 1, 1, False)])
        m2 = of_model.loops(of_model.build(dict(DOC, works={"w1": {"title": "S", "owner": "colleague", "doers": ["bot_search"],
                                                                   "loop": by_rung}}), rows2, at=self.NOW))["w1"]
        off = next(g for g in m2["metrics"]["wip_groups"] if g["rung"] == "offline")
        t = lambda hh: of_model.epoch(f"2026-11-03T{hh}:00Z")
        self.assertEqual(off["series"], [(t("01"), 1), (t("02"), 2), (t("04"), 1)])   # 2 over 1 from 02:00 to 04:00
        self.assertEqual(off["limit"], 1)
        self.assertEqual(self.card(rows, dict(self.SPEC, wip_arms=3))["wip"]["over"], True)   # no cells: 6 over 3

    def test_register_order_and_production_checkpoint(self):
        import of_loops
        rows = self.rows()[:4] + [self.ev(40, "2026-11-06T00:00Z", "of.loop_run", {"hypothesis": "h1", "rung": "shadow", "result": "no loss path"})]
        c = self.card(rows)
        self.assertEqual([h["id"] for h in c["register"]["open"]], ["h3", "h4", "h2"])   # voi per runner-hour
        self.assertEqual(c["checkpoint"]["days_since"], 2.0)
        self.assertFalse(c["checkpoint"]["overdue"])
        self.assertEqual(c["time_to_first_money_days"], 4.0)
        self.assertIn("last production checkpoint 2 d ago", of_loops.summary(c, of_model.epoch(self.NOW)))
        self.assertIsNone(of_loops.project("nothing", None, rows, of_model.epoch(self.NOW)))   # no loop, no events
        # an absent voi ranks as med, as of loop orders its register (docs/registry.md, Works, "The owner's measure")
        h6 = self.ev(41, "2026-11-02T04:00Z", "of.loop_hypothesis", {"id": "h6", "change": "h6", "cost": {"rung": "day_pass", "runner_h": 4}})
        self.assertEqual([h["id"] for h in self.card(rows + [h6])["register"]["open"]], ["h3", "h6", "h4", "h2"])

    def test_the_model_projects_loops_for_the_rules(self):
        doc = dict(DOC, works={"w1": {"title": "Search", "owner": "colleague", "doers": ["bot_search"], "loop": self.SPEC},
                               "w2": {"title": "No loop"}})
        chk = ev("m1", "2026-11-07T05:00Z", "of.mandate_check", "s-search",
                 {"verdict": "in_mandate", "command_class": "monitor", "model": "claude-opus-5-5"}, position="bot_search")
        rows = self.rows() + [chk]
        m = of_model.build(doc, rows, at=self.NOW)
        lp = of_model.loops(m)
        self.assertEqual(set(lp), {"w1", "other"})                        # a loop's events alone make it one
        w = lp["w1"]
        self.assertEqual((w["owner"], w["doers"], w["target"]["better"], w["babysit_model"]), ("colleague", ["bot_search"], "higher", "sonnet"))
        self.assertEqual([x["production"] for x in w["ladder_spec"]], [False, False, False, True, True])
        self.assertEqual(w["metrics"]["rungs"]["offline"], {"runs": 1, "cycle_time": 2.0, "wait_share": 0.5, "wait_runs": 1,
                                                            "wait_unobserved": 0})
        self.assertEqual(w["metrics"]["wip"][:2], [(of_model.epoch("2026-11-02T06:00Z"), 1), (of_model.epoch("2026-11-03T01:00Z"), 0)])
        self.assertEqual(w["metrics"]["production"], {"last_at": None, "days_since": None})
        self.assertEqual(w["metrics"]["babysit"], {"bot_search": {"runner": {}, "monitor": {"claude-opus-5-5": 1}}})
        self.assertEqual(next(h for h in w["hypotheses"] if h["id"] == "h1")["status"], "kept")
        self.assertEqual({r["rung"] for r in w["runs"]}, {"offline", "day_pass", "gate"})
        self.assertIsNone(w["target"]["segment"])                          # the target names no segment
        h5 = next(h for h in w["hypotheses"] if h["id"] == "h5")
        self.assertEqual((h5["change"], h5["predict"]), ("faster", "latency_p50_ms down 10%"))   # objective-drift reads both
        # the run: inputs present, and the two deciders
        have = of_diagnose.present(m, rows, of_model.epoch("2026-11-01T00:00Z"), of_model.epoch(self.NOW), of_diagnose.catalogue())
        self.assertIn("registry.works.loop", have)
        self.assertIn("of.loop_run", have)
        self.assertNotIn("of.loop_run", of_diagnose.present(m, rows, of_model.epoch("2026-11-07T12:00Z"),
                                                            of_model.epoch(self.NOW), of_diagnose.catalogue()))
        mk = lambda dec: {"decider": dec, "evidence": {"work": "w1"}}
        self.assertEqual(of_diagnose.decider_position(m, mk("doer"), "keeper"), "bot_search")
        self.assertEqual(of_diagnose.decider_position(m, mk("work_owner"), "keeper"), "colleague")
        self.assertEqual(set(of_model.restrict(m, {"colleague", "k8s_keeper"})["loops"]), {"w1"})   # the owner's unit sees it

    def test_of_platform_names(self):
        """docs/events.md: a status update by hypothesis with status_at, a run id in `run`, a park decision."""
        rows = [self.ev(1, "2026-11-02T00:00Z", "of.loop_hypothesis", {"id": "h1", "change": "x", "voi": "high"}),
                self.ev(2, "2026-11-02T00:00Z", "of.loop_hypothesis", {"hypothesis": "h2", "change": "y"}),
                self.ev(3, "2026-11-03T00:05Z", "of.loop_hypothesis", {"id": "h1", "status": "testing", "status_at": "2026-11-03T00:00Z"}),
                self.ev(4, "2026-11-03T02:00Z", "of.loop_run", {"run": "r-1", "hypothesis": "h1", "rung": "offline"}),
                self.ev(5, "2026-11-04T00:00Z", "of.loop_decision", {"hypothesis": "h2", "decision": "park"})]
        c = self.card(rows)
        h = {x["id"]: x for x in c["hypotheses"]}
        self.assertEqual((h["h1"]["status"], h["h1"]["status_at"]), ("testing", of_model.epoch("2026-11-03T00:00Z")))
        self.assertEqual(h["h2"]["status"], "parked")
        self.assertEqual(c["runs"][0]["id"], "r-1")
        self.assertEqual([x["id"] for x in c["register"]["parked"]], ["h2"])
        # reopen (of_platform, hand-over 7b804b09): a kept or parked hypothesis goes back to open, with its status update
        reopen = lambda i, ts, hid: [self.ev(i, ts, "of.loop_decision", {"hypothesis": hid, "decision": "reopen", "note": "new data"}),
                                     self.ev(i + 1, ts, "of.loop_hypothesis", {"id": hid, "status": "open", "status_at": ts})]
        kept = rows + [self.ev(6, "2026-11-04T01:00Z", "of.loop_decision", {"hypothesis": "h1", "decision": "keep"})]
        self.assertEqual((self.card(kept)["kept"], self.card(kept)["hit_rate"]), (1, 1.0))
        c = self.card(kept + reopen(7, "2026-11-05T00:00Z", "h1") + reopen(9, "2026-11-05T00:00Z", "h2"))
        h = {x["id"]: x for x in c["hypotheses"]}
        self.assertEqual((h["h1"]["status"], h["h2"]["status"]), ("open", "open"))
        self.assertEqual((c["kept"], c["decided"], c["hit_rate"]), (0, 0, None))
        self.assertEqual(sorted(x["id"] for x in c["register"]["open"]), ["h1", "h2"])
        self.assertEqual((c["register"]["last_kept"], c["register"]["parked"]), ([], []))
        again = self.card(kept + reopen(7, "2026-11-05T00:00Z", "h1") +
                          [self.ev(11, "2026-11-06T00:00Z", "of.loop_run", {"hypothesis": "h1", "rung": "offline"})])
        self.assertEqual(next(x for x in again["hypotheses"] if x["id"] == "h1")["status"], "testing")   # its next run
        self.assertEqual(again["decisions_all"][-1]["kind"], "reopen")

    def test_the_card_renders(self):
        c = self.card()

        class D:
            org, now, unit = "acme", of_model.epoch(self.NOW), None

            def loop_of(self, w):
                return c
        w = {"id": "w1", "title": "Search", "owner": "acme_throughput-owner"}
        html = of_studio._loop_card(D(), w) + of_studio._loops_table(D(), [(w, c)])
        for want in ("Development loop", "The latest runs measure latency_p50_ms", "plateau window: flat",
                     "No production checkpoint in the 6 d", "Hit rate 67% (2 of 3 decided)", "30 runner-h", "no cost recorded yet",
                     "production checkpoint overdue", "highest rung day_pass", "acme_throughput-owner"):
            self.assertIn(want, html)
        self.assertNotIn("<th>Segment</th>", html)

    def test_the_target_keeps_its_segment(self):
        # docs/registry.md Works (organic-framework PR 58): the controlled segment, the parts outside it as context, each
        # a text or a mapping {what, name}
        seg = {"start": "the input reaches our entry point", "end": "the output leaves our exit",
               "context": ["the network after the send", {"name": "rival_ordering", "what": "a third party's ordering rule"}]}
        spec = dict(self.SPEC, target=dict(self.SPEC["target"], segment=seg))
        c = self.card(spec=spec)
        self.assertEqual(c["target"]["segment"], seg)
        import of_loops
        ctx = lambda v: of_loops.spec_of(dict(spec, target=dict(spec["target"], segment=dict(seg, context=v))))["target"]["segment"]["context"]
        self.assertEqual(ctx("the network"), ["the network"])
        self.assertEqual(ctx(["a", {"name": "x"}, 7, {"what": "b"}]), ["a", {"what": "b"}])   # a part of another shape is left out

        class D:
            org, now, unit = "acme", of_model.epoch(self.NOW), None

            def loop_of(self, w):
                return c
        html = of_studio._loop_card(D(), {"id": "w1", "title": "Search", "owner": "x"})
        self.assertIn("the input reaches our entry point → the output leaves our exit", html)
        self.assertIn("the network after the send; a third party&#x27;s ordering rule (rival_ordering) (outside the segment", html)

    # The owner's measure (docs/registry.md, Works; RFC 0005 §4.2 and §7; hand-over d27fba5b): a target with decided
    OWN = dict(SPEC, target={"metric": "day pass USD", "better": "higher", "decided": "0a1b2c3d"},
               measures=[{"name": "latency_p50_ms", "to_target": "a faster answer wins more day passes"},
                         {"name": "rows_differing", "to_money": "0 rows: no lost candidate"}])

    @staticmethod
    def YES(did):   # the log's answer: of_loop.Yes, equal to (kind, id), with the cited words
        import of_loop
        return of_loop.Yes("ask", did, f'asked "p99 as the target?", chose option 1 "yes"') if did in ("0a1b2c3d", "0e9f8a7b") else None

    def change(self, **kw):
        return self.ev(60, "2026-11-07T05:00Z", "of.loop_decision", dict({"decision": "change_objective", "metric": "p99_ms"}, **kw))

    def test_the_owner_measure_in_the_projection(self):
        c = self.card(self.rows() + [self.change(decided="0e9f8a7b")], spec=self.OWN, resolve=self.YES)
        self.assertEqual(c["target"]["decided"], "0a1b2c3d")
        self.assertIsNone(c["target"]["money"])                                 # money is optional on it
        self.assertEqual({m["name"]: (m["to_target"], m["to_money"]) for m in c["measures"]},
                         {"latency_p50_ms": ("a faster answer wins more day passes", None),
                          "rows_differing": (None, "0 rows: no lost candidate")})
        self.assertEqual(c["drift"], [])                                        # runs on a to_target measure are tied
        self.assertEqual([(x["kind"], x["metric"], x["decided"], x["to_money"]) for x in c["decisions_all"]],
                         [("keep", None, None, None)] * 2 + [("drop", None, None, None), ("change_objective", "p99_ms", None, None)])
        # only the registry cites the owner's yes: a decision's own decided never counts (docs/registry.md, Works)
        self.assertEqual({k: c["decisions_all"][-1][k] for k in ("decided_unresolved", "decided_unresolved_why")},
                         {"decided_unresolved": "0e9f8a7b", "decided_unresolved_why": "decision"})
        # without decided, to_target ties nothing and the loop behaves as before
        plain = dict(self.OWN, target=dict(self.OWN["target"], decided=None, money="USD per day"))
        self.assertEqual(self.card(spec=plain, resolve=self.YES)["drift"], ["latency_p50_ms"])
        self.assertIsNone(self.card(spec=plain, resolve=self.YES)["target"]["decided"])
        self.assertNotIn("decided_unresolved", self.card(spec=plain, resolve=self.YES)["target"])
        blank = self.card(spec=dict(self.OWN, target=dict(self.OWN["target"], decided="  ")), resolve=self.YES)["target"]
        self.assertEqual((blank["decided"], blank.get("decided_unresolved")), (None, None))
        # a measure with neither chain still drifts on the owner's measure
        far = dict(self.OWN, measures=[{"name": "latency_p50_ms"}])
        self.assertEqual(self.card(spec=far, resolve=self.YES)["drift"], ["latency_p50_ms"])
        # the rules read the same through the model
        doc = dict(DOC, works={"w1": {"title": "Search", "owner": "colleague", "doers": ["bot_search"], "loop": self.OWN}})
        lp = of_model.loops(of_model.build(doc, self.rows() + [self.change(decided="0e9f8a7b")], at=self.NOW,
                                           resolve=self.YES))["w1"]
        self.assertEqual((lp["target"]["decided"], lp["measures"][0]["to_target"], lp["decisions_all"][-1]["decided"]),
                         ("0a1b2c3d", "a faster answer wins more day passes", None))
        self.assertEqual(lp["target"]["decided_words"], 'asked "p99 as the target?", chose option 1 "yes"')
        # by default the model looks each id up in this machine's log, bound to the work
        import of_loops
        from unittest import mock
        seen = []
        doc2 = dict(doc, goals={"g-speed": {"title": "Speed", "rank": 1, "measure": "p99", "decided": "01a1d957-aaaa#1"}},
                    works={"w1": dict(doc["works"]["w1"], goal="g-speed")})
        with mock.patch.object(of_loops, "log_resolver", return_value=lambda did, work=None: seen.append(
                (did, work)) or self.YES(did)):
            lp = of_model.loops(of_model.build(doc2, self.rows() + [self.change(decided="0e9f8a7b")], at=self.NOW))["w1"]
        self.assertEqual(lp["target"]["decided"], "0a1b2c3d")
        self.assertEqual(seen, [("0a1b2c3d", "w1")])                            # the target's id only, for its work

    def test_a_decided_that_does_not_resolve_counts_as_none(self):
        # docs/registry.md, Works, "Where it is read, and how it is checked": an id the log does not hold as a person's
        # yes gives no exception; the projection names it in decided_unresolved, with why (of_field-analyst's contract)
        import of_loops
        rows = self.rows() + [self.change(decided="0f0f0f0f")]
        for resolve, why in ((lambda did: None, "not_found"), (lambda did: of_loops.UNREAD, "unread"), (None, "not_looked_up")):
            c = self.card(rows, spec=self.OWN, resolve=resolve)
            t = c["target"]
            self.assertEqual((t["decided"], t["decided_unresolved"], t["decided_unresolved_why"]), (None, "0a1b2c3d", why))
            self.assertEqual(c["drift"], ["latency_p50_ms"])                    # to_target ties nothing then
            last = c["decisions_all"][-1]
            self.assertEqual((last["decided"], last["decided_unresolved"], last["decided_unresolved_why"]), (None, "0f0f0f0f", "decision"))
        self.assertNotIn("decided_unresolved", c["decisions_all"][0])           # a decision naming no yes has none
        card, table = self.html(self.card(rows, spec=dict(self.OWN, target=dict(self.OWN["target"], money="USD per day")),
                                          resolve=lambda did: None))
        self.assertIn("<tr><th>Decided</th><td>0a1b2c3d: does not count, since this machine&#x27;s log holds no such yes", card)
        self.assertIn("<tr><th>Money</th><td>USD per day</td></tr>", card)    # shown as a loop priced in money
        self.assertIn("<h3>Cost this week</h3>", card)
        self.assertIn("give it no price in money", card)
        self.assertIn("p99_ms · names 0f0f0f0f as the owner's yes, which does not count: a loop decision never cites the owner&#x27;s yes", card)
        # the registry's target may cite a prompt; a decision citing one, or a resolving ask, still does not count
        import of_loop
        c = self.card(rows, spec=self.OWN, resolve=lambda did: of_loop.Yes("prompt", did, "p99 it is"))
        self.assertEqual((c["target"]["decided"], c["target"]["decided_words"]), ("0a1b2c3d", "p99 it is"))
        self.assertEqual(c["decisions_all"][-1]["decided_unresolved_why"], "decision")
        self.assertIn("decided 0a1b2c3d does not resolve as the owner&#x27;s yes: priced in money", table)

    def test_the_log_resolver(self):
        # resolved as `of` resolves it, by bin/of's own org_resolver over of_platform's of_loop.resolve_decided (hand-over
        # f4ec11bc from of_architect; docs/registry.md, People, "A person's conductor"): each id looked up once; UNREAD
        # when the store will not open
        import tempfile
        from unittest import mock
        import of_loops
        from tests.test_loop import Yeses
        docs = {"lab": {"tenant": "t1", "owner": "pat", "people": {"pat": {"conductors": ["lab_conductor"]}},
                        "positions": [{"name": "lab_conductor", "role": "conductor"}, {"name": "lab_doer"}]},
                "other": {"tenant": "t1", "owner": "lee", "people": {"lee": {"conductors": ["other_conductor"]}},
                          "positions": [{"name": "other_conductor", "role": "conductor"}]}}
        positions = [dict(p, _org=o) for o, x in docs.items() for p in x["positions"]]
        with tempfile.TemporaryDirectory() as d:
            y = Yeses(d)
            resolver = lambda org, docs=docs: of_loops.log_resolver(y.conn, org=org, docs=docs, positions=positions)
            r = resolver("lab")
            got = of_loops.for_work(r, "w-speed")(y.ask + "#1")                # an ask filed for the work, its option chosen
            self.assertEqual(got, ("ask", y.ask))
            self.assertIn('chose option 1 "yes, p50 is the target"', got.words)
            self.assertIsNone(r(y.ask + "#1"))                                 # bound to no work: no ask counts
            self.assertIsNone(r(y.ask))                                        # an ask without its option
            self.assertIsNone(of_loops.for_work(r, "w-speed")(y.refused + "#1"))   # the owner chose another option
            self.assertIsNone(of_loops.for_work(r, "w-speed")(y.other + "#1"))     # another work's ask
            self.assertIsNone(of_loops.for_work(r, "w-speed")(y.unmarked + "#1"))  # filed without its yes option
            self.assertEqual(r(y.prompt), ("prompt", y.prompt))                # typed in the owner's listed conductor
            self.assertIsNone(r(y.elsewhere))                                  # typed in a doer's pane
            self.assertIsNone(r(y.injected))
            with mock.patch("of_loop.resolve_decided", side_effect=AssertionError("looked up twice")):
                self.assertEqual(r(y.prompt), ("prompt", y.prompt))
            # where Studio and `of` used to differ: Studio took a prompt typed in any listed organization's conductor,
            # `of` only one its organization lists for its owner. Another organization's conductor counts for nothing
            # here, and the two now agree for every organization
            self.assertIsNone(resolver("other")(y.prompt))
            of = of_loops.of_cli()
            for org in ("lab", "other"):
                for did in (y.prompt, y.elsewhere):
                    self.assertEqual(bool(resolver(org)(did)), bool(of.org_resolver(docs, positions, org, y.conn)(did)))
            # no owner named, or no organization: no prompt counts, and an ask filed for the work still does
            bare = dict(docs, lab={k: v for k, v in docs["lab"].items() if k != "owner"})
            self.assertIsNone(resolver("lab", bare)(y.prompt))
            self.assertEqual(of_loops.for_work(resolver("lab", bare), "w-speed")(y.ask + "#1"), ("ask", y.ask))
            self.assertIsNone(resolver(None)(y.prompt))
            y.conn.close()
            with mock.patch.dict(os.environ, {"OF_DB": os.path.join(d, "missing", "of.db")}):
                self.assertEqual(of_loops.log_resolver(org="lab")(y.prompt), of_loops.UNREAD)
            # bin/of mid-edit (2026-11-17: an AttributeError from its registry read stopped a whole render): UNREAD
            broken = type("Of", (), {"registry_docs": staticmethod(lambda: (_ for _ in ()).throw(AttributeError("x")))})
            with mock.patch.object(of_loops, "of_cli", return_value=broken):
                self.assertEqual(of_loops.log_resolver(conn=object(), org="lab")(y.prompt), of_loops.UNREAD)
        # the model, Studio's own cards and of works ask it for the work's organization
        seen = []
        doc = dict(DOC, works={"w1": {"title": "Search", "owner": "colleague", "doers": ["bot_search"], "loop": self.OWN}})
        with mock.patch.object(of_loops, "log_resolver", side_effect=lambda **kw: seen.append(kw.get("org")) or (lambda did, work=None: self.YES(did))):
            of_model.build(doc, self.rows(), at=self.NOW, org="lab")
            of_model.build(dict(doc, organization="acme"), self.rows(), at=self.NOW)
        self.assertEqual(seen, ["lab", "acme"])

    def html(self, c, w=None, spend=None):
        class D:
            org, now, unit = "acme", of_model.epoch(self.NOW), None

            def loop_of(self, w):
                return c
        from unittest import mock
        w = w or {"id": "w1", "title": "Search", "owner": "acme_throughput-owner", "goal": "g-speed"}
        with mock.patch.object(of_studio, "goal_spend", return_value=spend):
            return of_studio._loop_card(D(), w), of_studio._loops_table(D(), [(w, c)])

    def test_the_card_on_the_owner_measure(self):
        card, table = self.html(self.card(self.rows() + [self.change(decided="0e9f8a7b")], spec=self.OWN, resolve=self.YES))
        self.assertIn("<tr><th>Decided</th><td>0a1b2c3d (asked &quot;p99 as the target?&quot;, chose option 1 &quot;yes&quot;): "
                      "the yes of the goal&#x27;s owner on this measure", card)
        self.assertNotIn("<th>Money</th>", card)
        self.assertIn("Cost this week, and money as a reading", card)
        self.assertIn("No money line given.", card)                             # its absence is no mark
        self.assertNotIn('class="crit"', card)
        self.assertNotIn("not the target", card + table)                        # tied by to_target: no drift mark
        self.assertIn("change_objective</b>: p99_ms · names 0e9f8a7b as the owner's yes, which does not count", card)
        self.assertIn("the owner&#x27;s measure, decided 0a1b2c3d", table)
        # a money line and the goal's spend/usage are readings beside the cost (legacy v1 without billing never claims cash spend)
        own = dict(self.OWN, target=dict(self.OWN["target"], money="USD per day"))
        card, _ = self.html(self.card(spec=own, resolve=self.YES),
                            spend={"goals": {"g-speed": {"cost_usd": 1234.4, "fresh": 2.5e6, "responses": 9}}})
        self.assertIn("Money: USD per day · the goal g-speed used 2.5M fresh tokens ($1,234 API list equiv; billing unknown) this month.", card)
        # API-billed goal shows actual API spend
        card_api, _ = self.html(self.card(spec=own, resolve=self.YES),
                                spend={"billing": {"mode": "api"},
                                       "goals": {"g-speed": {"cost_usd": 1234.4, "api_cost_usd": 1234.4,
                                                             "list_cost_usd": 1234.4, "fresh": 2.5e6, "responses": 9}}})
        self.assertIn("Money: USD per day · the goal g-speed spent $1,234 API, 2.5M fresh tokens this month.", card_api)
        # drift on the owner's measure asks to tie the metric or for the owner's yes, never for a price
        card, table = self.html(self.card(spec=dict(self.OWN, measures=[{"name": "latency_p50_ms"}]), resolve=self.YES))
        self.assertIn("tie the metric to the target, or get the owner's yes on a new measure", card)
        self.assertNotIn("price in money", card)
        self.assertIn("measures latency_p50_ms, not the target", table)

    # docs/registry.md, Works, "Where a reading is taken" (hand-over 18c240ff): a proxy measure and its runs
    SEEN = dict(SPEC, target=dict(SPEC["target"], observed_at="the replay ledger"),
                measures=SPEC["measures"] + [{"name": "latency_p50_ms", "observed_at": "our nodes receive log",
                                              "proxy_for": {"at": "the block builder",
                                                            "valid_when": "one of our nodes built the block"},
                                              "to_money": "a ms buys races"}])
    ELSEWHERE = {"for": "the block builder", "valid_when": "one of our nodes built the block"}

    def seen_rows(self):
        run = lambda i, ts, hid, rung, value, **kw: self.ev(i, ts, "of.loop_run",
                                                            dict({"hypothesis": hid, "rung": rung, "value": value}, **kw))
        return self.rows() + [
            run(24, "2026-11-07T06:00Z", "h4", "day_pass", 330, observed_at="our nodes receive log",
                proxy=dict(self.ELSEWHERE, held="held")),                       # limited to the data where it held
            run(25, "2026-11-07T07:00Z", "h4", "day_pass", 400, observed_at="our nodes receive log", result="speed buys little",
                proxy=dict(self.ELSEWHERE, held="not_held")),
            run(26, "2026-11-07T08:00Z", "h5", "gate", 33, metric="latency_p50_ms", proxy={"held": "held"}),
            run(27, "2026-11-07T09:00Z", "h5", "gate", 31, metric="latency_p50_ms", proxy={"held": "maybe"})]

    def test_a_run_not_observed_in_the_projection(self):
        import of_loops
        c = self.card(self.seen_rows(), spec=self.SEEN)
        self.assertEqual(c["target"]["observed_at"], "the replay ledger")
        runs = {r["id"]: r for r in c["runs"]}
        self.assertEqual((runs["el25"]["observed_at"], runs["el25"]["proxy"], runs["el25"]["result"]),
                         ("our nodes receive log", dict(self.ELSEWHERE, held="not_held"), "speed buys little"))
        self.assertIsNone(runs["el25"]["accepted"])
        # a run the event does not mark takes its measure's point and proxy, held unknown; a target's run its point
        self.assertEqual((runs["el20"]["observed_at"], runs["el20"]["proxy"]),
                         ("our nodes receive log", dict(self.ELSEWHERE, held="unknown")))
        self.assertEqual((runs["el11"]["observed_at"], runs["el11"]["proxy"]), ("the replay ledger", None))
        self.assertEqual(runs["el26"]["proxy"], dict(self.ELSEWHERE, held="held"))      # its parts from the measure
        self.assertEqual(runs["el27"]["proxy"]["held"], "unknown")                       # an unknown word is unknown
        self.assertEqual([of_loops.observed(runs[i]) for i in ("el11", "el24", "el25", "el20", "el26", "el27")],
                         [True, True, False, False, True, False])
        # the curve of the target, and so its gains, plateau and checkpoints, leave out the run not observed
        self.assertEqual([p[1] for p in c["curve"]], [211.7, 325.8, 326.0, 326.2, 326.4, 330])
        self.assertEqual(max(x["best"] for x in c["trend"]["checkpoints"] if x["best"] is not None), 330)
        self.assertEqual(of_loops.not_observed_text(runs["el25"]),
                         "not observed at the block builder; its reading at our nodes receive log is a proxy (day pass USD "
                         "400), valid only when one of our nodes built the block, which did not hold")
        self.assertEqual(of_loops.not_observed_text(runs["el27"]),
                         "not observed at the block builder; its reading at our nodes receive log is a proxy (latency_p50_ms "
                         "31), valid only when one of our nodes built the block, which is not known to hold")
        # a loop whose readings name no proxy keeps every run in its curve
        c = self.card()
        self.assertTrue(all(r["proxy"] is None for r in c["runs"]))
        self.assertEqual(len(c["curve"]), 5)

    def test_the_card_shows_not_observed(self):
        card, _ = self.html(self.card(self.seen_rows(), spec=self.SEEN))
        self.assertIn("<tr><th>Observed at</th><td>the replay ledger</td></tr>", card)
        not_held = ("not observed at the block builder; its reading at our nodes receive log is a proxy (day pass USD 400), "
                    "valid only when one of our nodes built the block, which did not hold")
        # the rung's last result: not observed first, its result as the proxy's
        self.assertIn(f'<td class="why"><b>{not_held}</b><div class="src">from the proxy: speed buys little</div>', card)
        self.assertIn("<h3>Not observed", card)
        self.assertIn(f"<b>day_pass</b> h4: {not_held} · from the proxy: speed buys little</li>", card)
        self.assertIn("1 run on the target is not observed where its event happens, and the curve leaves it out.", card)
        self.assertIn("(latency_p50_ms 31), valid only when one of our nodes built the block, which is not known to hold", card)
        self.assertEqual(card.count("400"), card.count("(day pass USD 400)"))   # never the number alone
        self.assertNotIn(">400<", card)                                          # nor on the curve's scale
        self.assertIn(">330<", card)

    # docs/registry.md, Works, "A run names where its reading was taken" (hand-over 3b45a2a1)
    def locate(self, i, ts, run, **kw):   # of loop locate (docs/events.md, of.loop_run_located)
        return self.ev(i, ts, "of.loop_run_located", dict({"run": run, "by": "bot_search"}, **kw))

    def test_a_run_not_located_and_located_later(self):
        import of_loops
        rows = self.rows() + [
            self.ev(23, "2026-11-07T05:00Z", "of.loop_run", {"hypothesis": "h5", "rung": "gate", "value": 30,
                                                            "metric": "port_ms", "observed_at": "our clocks", "direct": True}),
            self.locate(24, "2026-11-07T10:00Z", "el22", observed_at="our clocks", direct=True),
            self.locate(25, "2026-11-07T11:00Z", "el21", observed_at="our nodes receive log",
                        proxy={"for": "the block builder", "valid_when": "one of our nodes built the block", "held": "not_held"})]
        c = self.card(rows)
        runs = {r["id"]: r for r in c["runs"]}
        self.assertEqual(len(c["runs"]), len(self.card()["runs"]) + 1)          # a locate adds no run
        # the old shape the store keeps from 2026-11-15, an of.loop_run with no rung and a reading point: a locate too,
        # read as of_loop.register reads it (of_review on PR 199)
        import of_loop
        old = [dict(x, name="of.loop_run") for x in rows if x["name"] == "of.loop_run_located"]
        olds = [x for x in rows if x["name"] != "of.loop_run_located"] + old
        self.assertEqual([r for r in self.card(olds)["runs"]], c["runs"])
        self.assertTrue(all(of_loop.is_locate(x["payload"]) for x in old))
        reg = of_loop.register(olds, "w1", self.SPEC)
        hyp = reg["hypotheses"] if isinstance(reg, dict) else reg
        self.assertEqual(sum(h.get("runs") or 0 for h in hyp), len(c["runs"]))     # the CLI counts the same runs
        stray = self.locate(27, "2026-11-07T12:00Z", "no-such-run", observed_at="x", direct=True)
        self.assertEqual(self.card(rows + [stray])["runs"], c["runs"])              # a locate of no recorded run: nothing
        # the model's projection, which the rules read, applies it too
        doc = dict(DOC, works={"w1": {"title": "Search", "owner": "colleague", "doers": ["bot_search"], "loop": self.SPEC}})
        built = {r["id"]: r for r in of_model.loops(of_model.build(doc, rows, at=self.NOW))["w1"]["runs"]}
        self.assertEqual((built["el22"]["observed_at"], built["el22"]["direct"]), ("our clocks", True))
        self.assertIn("of.loop_run_located", of_studio.kinds())                     # the page loads it
        # a metric neither the target's nor a declared measure's, stating no point: not located
        self.assertEqual((runs["el20"]["observed_at"], runs["el20"]["direct"], runs["el20"]["proxy"], runs["el20"]["located_at"]),
                         (None, False, None, None))
        self.assertFalse(of_loops.observed(runs["el20"]))
        self.assertEqual(of_loops.unseen_text(runs["el20"]), "not located: nobody named where its reading (latency_p50_ms "
                                                             "41) was taken, so it counts as a proxy not shown to hold")
        self.assertTrue(of_loops.observed(runs["el23"]) and runs["el23"]["direct"])   # stated where, and direct
        # located later: from the locate's own time, with what it held before kept
        self.assertEqual((runs["el22"]["observed_at"], runs["el22"]["direct"], runs["el22"]["located_at"]),
                         ("our clocks", True, of_model.epoch("2026-11-07T10:00Z")))
        self.assertEqual(runs["el22"]["as_recorded"], {"observed_at": None, "direct": False, "proxy": None})
        self.assertEqual(runs["el22"]["value"], 35)                                 # the run's own fields stay
        self.assertTrue(of_loops.observed(runs["el22"]))
        self.assertEqual(runs["el21"]["proxy"], {"for": "the block builder", "valid_when": "one of our nodes built the block",
                                                 "held": "not_held"})
        self.assertFalse(of_loops.observed(runs["el21"]))
        self.assertNotIn("as_recorded", runs["el20"])
        # a run on a target whose registry names no observed_at is not located, and out of the curve until located
        bare = dict(self.SPEC, target={k: v for k, v in self.SPEC["target"].items() if k != "observed_at"})
        self.assertEqual(self.card(spec=bare)["curve"], [])
        c = self.card(self.rows() + [self.locate(26, "2026-11-08T00:00Z", "el18", observed_at="the replay", direct=True)], spec=bare)
        self.assertEqual([p[1] for p in c["curve"]], [326.4])
        card, _ = self.html(self.card(rows))
        self.assertIn("<b>gate</b> h5: not located: nobody named where its reading (latency_p50_ms 41) was taken, so it counts "
                      "as a proxy not shown to hold</li>", card)
        self.assertIn("(latency_p50_ms 38), valid only when one of our nodes built the block, which did not hold · located "
                      "2026-11-07 11:00</li>", card)
        self.assertNotIn("latency_p50_ms 35)", card)                                 # located direct: out of the list
        self.assertIn("A run is located when its metric is the target&#x27;s or a declared measure&#x27;s", card)

    def test_a_money_line_on_a_proxy_chain(self):
        cp = {"at": "live profit", "valid_when": "the replay holds the outside fixed"}
        spec = dict(self.SPEC, target=dict(self.SPEC["target"], chain_proxy_for=cp),
                    measures=self.SPEC["measures"] + [{"name": "port_ms", "observed_at": "our clocks", "to_money": "races won",
                                                       "chain_proxy_for": {"at": "the block builder",
                                                                           "valid_when": "one of our nodes built the block"}},
                                                      {"name": "race_ms", "observed_at": "our nodes",
                                                       "proxy_for": {"at": "the block builder", "valid_when": "ours built it"},
                                                       "to_target": "a ms off the race"}])
        c = self.card(spec=spec)
        self.assertEqual(c["target"]["chain_proxy_for"], cp)
        card, _ = self.html(c)
        self.assertIn("<tr><th>Money</th><td>USD per day (a proxy: it stands for live profit, valid only when the replay holds "
                      "the outside fixed)</td></tr>", card)
        self.assertIn('<td><code>port_ms</code></td><td class="why">our clocks</td><td class="why">to money: races won'
                      '<div class=src>a proxy: it stands for the block builder, valid only when one of our nodes built the '
                      'block</div></td>', card)
        self.assertIn('<td><code>race_ms</code></td><td class="why">our nodes<div class="src">a proxy for the block builder, '
                      'valid only when ours built it</div></td><td class="why">to the target: a ms off the race</td>', card)
        own = dict(spec, target=dict(spec["target"], decided="0a1b2c3d"))   # the owner's measure: money as a reading
        card, _ = self.html(self.card(spec=own, resolve=self.YES))
        self.assertIn("Money: USD per day (a proxy: it stands for live profit, valid only when the replay holds the outside "
                      "fixed).", card)

    # docs/diagnose.md 2.29 (ap.loop-stalled; of_field-analyst, message 01a1e125-c75b): the card carries the stated
    # waits and the work's state, and Studio shows per work the hours since the last run, the current wait, and the
    # stall from the rule's own clock
    def wait(self, i, ts, **kw):   # of loop wait (of.loop_wait)
        return self.ev(i, ts, "of.loop_wait", dict({"on": "runner", "ref": "job-7", "by": "bot_search"}, **kw))

    def test_the_stall_clock_per_work(self):
        import of_diagnose, of_diagnose_rules
        now = of_model.epoch(self.NOW)
        th = of_diagnose.catalogue()["rules"]["loop-stalled"]["thresholds"]
        c = self.card()                                       # last run 2026-11-07 04:00, h5 in testing, nothing stated
        self.assertEqual((c["waits"], c["state"]), ([], None))
        k = of_studio._loop_clock(c, now)
        st = of_diagnose_rules.loop_stall(c, now, th)
        self.assertEqual((k["last_run"], k["hours"]), (of_model.epoch("2026-11-07T04:00Z"), 20.0))
        self.assertEqual((k["clock"], k["stall"]), (of_diagnose_rules.loop_clock(c, now, th), st))   # one clock with
        self.assertEqual(k["text"], of_diagnose_rules.stall_text(st))                                  # the rule
        self.assertEqual((st["part"], st["level"], st["testing"]), ("silent", "conductor", ["h5"]))
        card, table = self.html(c)
        self.assertIn("<tr><th>Last run</th><td>2026-11-07 04:00 UTC, 20 h ago</td></tr>", card)
        self.assertIn("<tr><th>Waits on</th><td>nothing stated since the last run or decision, 20 h ago (run el22 at "
                      "2026-11-07 04:00 UTC)</td></tr>", card)
        self.assertIn(f'<span class="flag breach">stalled</span> {of_studio.e(k["text"])} ', card)
        self.assertIn("last run 20 h ago", table)
        self.assertIn('<span class="flag breach">stalled 20 h</span>', table)
        # a wait stated after the last run holds the clock until its expect_at
        held = self.card(self.rows() + [self.wait(40, "2026-11-07T20:00Z", expect_at="2026-11-08T06:00:00Z",
                                                  note="day pass queued")])
        self.assertEqual(held["waits"], [{"ts": of_model.epoch("2026-11-07T20:00Z"), "on": "runner", "ref": "job-7",
                                          "expect_at": of_model.epoch("2026-11-08T06:00Z"), "ended_at": None,
                                          "hypothesis": None, "by": "bot_search", "note": "day pass queued"}])
        k = of_studio._loop_clock(held, now)
        self.assertEqual((k["stall"], k["clock"]["part"], k["clock"]["hours"]), (None, "held", -6.0))
        card, table = self.html(held)
        self.assertIn("<tr><th>Waits on</th><td>runner job-7, expected by 2026-11-08 06:00 UTC, 6 h left (stated "
                      "2026-11-07 20:00 UTC by bot_search: day pass queued)</td></tr>", card)
        self.assertIn("last run 20 h ago · waits on runner job-7 until 2026-11-08 06:00 (6 h left)", table)
        self.assertNotIn("stalled", card + table)
        # its expect_at passed: the clock runs again from then, at the owner's level under 8 h
        over = self.card(self.rows() + [self.wait(40, "2026-11-07T18:00Z", expect_at="2026-11-07T19:00:00Z")])
        k = of_studio._loop_clock(over, now)
        self.assertEqual((k["stall"]["part"], k["stall"]["level"], k["stall"]["hours"]), ("wait_over", "owner", 5.0))
        card, table = self.html(over)
        self.assertIn("runner job-7, expected by 2026-11-07 19:00 UTC: passed 5 h ago (stated", card)
        self.assertIn("its wait on runner job-7 passed at 2026-11-07 19:00", table)
        self.assertIn('<span class="flag">stalled 5 h</span>', table)
        # a wait stated before the last progress holds nothing; below the threshold, the hours since that progress
        self.assertIsNone(of_studio._loop_clock(self.card(self.rows() + [self.wait(40, "2026-11-07T01:00Z",
                                                                                   expect_at="2026-11-09T00:00:00Z")]), now)["clock"]["wait"])
        early = self.card(self.rows() + [self.ev(41, "2026-11-07T22:00Z", "of.loop_run", {"hypothesis": "h5", "rung": "gate",
                                                                                         "value": 33, "metric": "latency_p50_ms"})])
        card, table = self.html(early)
        self.assertIn("<td>nothing stated since the last run or decision, 2 h ago (run el41 at 2026-11-07 22:00 UTC)</td>", card)
        self.assertIn("last run 2 h ago · 2 h since the last run or decision", table)
        self.assertNotIn("stalled", card + table)
        # a wait on an ask ends when the ask stops waiting, if before its expect_at (docs/registry.md, Works, "A stated
        # wait"; of_architect, message 01a1e12a-e961): the asks view says when, matched by id or a unique prefix
        import of_loops
        aid = "01a1e0aa-1111-7000-8000-000000000001"
        answered = [{"event_id": aid, "state": "answered", "closed_at": "2026-11-07T19:00:00Z"}]
        on_ask = self.rows() + [self.wait(40, "2026-11-07T18:00Z", on="ask", ref=aid, expect_at="2026-11-08T06:00:00Z")]
        c = of_loops.project("w1", self.SPEC, on_ask, now, asks=of_loops.ask_ends(asks=answered))
        self.assertEqual(c["waits"][0]["ended_at"], of_model.epoch("2026-11-07T19:00Z"))
        k = of_studio._loop_clock(c, now)                                     # the clock counts again from the answer
        self.assertEqual((k["stall"]["part"], k["stall"]["hours"]), ("wait_over", 5.0))
        card, table = self.html(c)
        self.assertIn("ask 01a1e0aa-1111-7000-8000-000000000001: ended at 2026-11-07 19:00 UTC, when the ask was answered or "
                      "withdrawn: the clock counts again from then, 5 h ago (stated", card)
        self.assertIn("its wait on ask 01a1e0aa-1111-7000-8000-000000000001 ended at 2026-11-07 19:00", table)
        end = lambda asks, ref=aid: of_loops.ask_ends(asks=asks)(ref)
        self.assertEqual(end(answered, "01a1e0aa"), of_model.epoch("2026-11-07T19:00Z"))    # a prefix, as of asks takes it
        self.assertIsNone(end(answered, "01a1e0a"))                                          # too short to name one
        self.assertIsNone(end(answered + [{"event_id": "01a1e0aa-2222", "state": "withdrawn",
                                           "closed_at": "2026-11-07T19:30:00Z"}], "01a1e0aa"))  # two match: none
        self.assertIsNone(end([dict(answered[0], state="open", closed_at=None)]))
        self.assertIsNone(end([dict(answered[0], state="escalated")]))      # it waits on the founder's copy now
        self.assertEqual(end([dict(answered[0], state="answered_upstream", settled_at="2026-11-07T22:00:00Z")]),
                         of_model.epoch("2026-11-07T22:00Z"))                # settled through that copy
        # not before its expect_at, or not by now: it has not ended early
        for closed in ("2026-11-08T07:00:00Z", "2026-11-08T01:00:00Z"):
            late = [dict(answered[0], closed_at=closed)]
            self.assertIsNone(of_loops.project("w1", self.SPEC, on_ask, now, asks=of_loops.ask_ends(asks=late))
                              ["waits"][0]["ended_at"])
        self.assertIsNone(self.card(on_ask)["waits"][0]["ended_at"])         # no asks given: none has ended
        # the calendar holds nothing
        cal = self.card(self.rows() + [self.wait(40, "2026-11-07T20:00Z", on="calendar", ref="locked week",
                                                 expect_at="2026-11-20T00:00:00Z")])
        k = of_studio._loop_clock(cal, now)
        self.assertEqual(k["stall"]["part"], "calendar")
        card, table = self.html(cal)
        self.assertIn("<td>calendar locked week, until 2026-11-20 00:00 UTC: on the calendar, which holds no clock (stated", card)
        self.assertIn("waits only on the calendar (calendar)", table)
        # a work its keeper parked or finished stops the clock: the registry's state, or Studio's row's status
        import of_loops
        for work, state in (({"state": "parked"}, "parked"), ({"status": "finished", "state": "quiet"}, "done"),
                            ({"state": "active"}, None)):
            c = of_loops.project("w1", self.SPEC, self.rows(), now, work=work)
            self.assertEqual(c["state"], state)
            self.assertEqual(of_studio._loop_clock(c, now)["clock"] is None, state is not None)
        idle = [r for r in self.rows() if (r["payload"].get("id") or r["payload"].get("hypothesis")) != "h5"]
        self.assertIn("<tr><th>Waits on</th><td>no hypothesis in testing, so the stall clock does not run</td></tr>",
                      self.html(self.card(idle))[0])
        self.assertIn("<tr><th>State</th><td>parked, as its structure keeper set it: the stall clock stops</td></tr>",
                      self.html(of_loops.project("w1", self.SPEC, self.rows(), now, work={"state": "parked"}))[0])
        # the model's projection, which the rule reads, carries both; the page and the listener's view load the waits
        rows = self.rows() + [self.wait(40, "2026-11-07T20:00Z", expect_at="2026-11-08T06:00:00Z")]
        doc = dict(DOC, works={"w1": {"title": "Search", "owner": "colleague", "doers": ["bot_search"], "loop": self.SPEC,
                                      "state": "parked"}})
        lp = of_model.loops(of_model.build(doc, rows, at=self.NOW))["w1"]
        self.assertEqual((len(lp["waits"]), lp["state"]), (1, "parked"))
        import of_studio_views
        self.assertIn("of.loop_wait", of_studio.kinds())
        self.assertEqual(set(of_studio_views.LOOP_KINDS), set(of_loops.KINDS))
        self.assertEqual(set(of_model.LOOP_KINDS), set(of_loops.KINDS))

    def test_a_loop_without_decided_keeps_its_card(self):
        card, table = self.html(self.card())
        self.assertIn("<tr><th>Observed at</th><td>the day pass replay</td></tr>", card)
        bare = dict(self.SPEC, target={k: v for k, v in self.SPEC["target"].items() if k != "observed_at"})
        self.assertIn("<tr><th>Observed at</th><td>not named: the target&#x27;s observed_at in the registry",
                      self.html(self.card(spec=bare))[0])
        self.assertIn("<tr><th>Money</th><td>USD per day</td></tr>", card)
        self.assertNotIn("<th>Decided</th>", card)
        self.assertIn("<h3>Cost this week</h3>", card)
        self.assertIn("give it no price in money", card)
        self.assertNotIn("owner&#x27;s measure", card + table)


class StandingWorkTest(unittest.TestCase):
    """A standing work (docs/registry.md, of_architect 2026-11-10): never derived as done; progress is the loop
    target's trend by checkpoint, not stages; past review only when its last loop decision is older than
    checkpoint_days."""

    def setUp(self):
        import tempfile
        import yaml
        self.tmp = tempfile.TemporaryDirectory()
        repo = os.path.join(self.tmp.name, "org")
        os.makedirs(os.path.join(repo, "registry"))
        base = {"title": "Search", "kind": "project", "doc": "arb:docs/x.md", "systems": ["bot"], "owner": "bot_operator",
                "doers": ["bot_search"], "review": "2026-11-03",
                "stages": [{"id": "s1", "done_when": "x", "state": "done"}], "loop": LoopTest.SPEC}
        with open(os.path.join(repo, "registry", "works.yaml"), "w") as fh:
            yaml.safe_dump({"works": {"w1": dict(base, standing=True), "w2": base}}, fh)
        self.org = {"name": "acme", "repo": repo, "paths": [self.tmp.name]}

    def tearDown(self):
        self.tmp.cleanup()

    def works(self, now):
        import of_works
        rows = LoopTest().rows()
        m = of_model.build(DOC, rows, at=now)
        return {w["id"]: w for w in of_works.rows_for(m, rows, self.org, of_model.epoch(now))}

    def test_trend_instead_of_stages_and_review_by_decision(self):
        ws = self.works("2026-11-08T00:00Z")
        w, plain = ws["w1"], ws["w2"]
        self.assertTrue(w["standing"])
        self.assertNotEqual(w["state"], "done")
        self.assertEqual((w["stages"], w["stage_summary"]), ([], None))
        self.assertEqual(plain["stage_summary"], "1 of 1 done")
        self.assertEqual(w["trend_summary"], "day pass USD: 325.8 → 326.4 by 3-day checkpoint (+0.2%)")
        self.assertEqual([c["best"] for c in w["trend"]["checkpoints"]], [325.8, 326.4])
        self.assertFalse(w["past_review"])        # the last decision (11-05 01:00) is under 3 days old
        self.assertTrue(plain["past_review"])     # its review date passed with no progress
        self.assertTrue(self.works("2026-11-08T02:00Z")["w1"]["past_review"])

    def test_row_and_card(self):
        now = of_model.epoch("2026-11-08T00:00Z")
        rows = LoopTest().rows()
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now, d.rows, d.unit = ["acme"], "acme", now, rows, None
        d.a, d.b = now - 7 * 86400, now
        d.compute(of_model.build(DOC, rows, at=now, org="acme", rev="x", window_h=168), None)
        w = self.works("2026-11-08T00:00Z")["w1"]
        row, card = of_studio._work_row(w, d), of_studio._work_card(d, w)
        self.assertIn(" · standing</td>", row)
        self.assertIn("day pass USD: 325.8 → 326.4 by 3-day checkpoint (+0.2%)", row)
        for want in ("standing: no final end", "a checkpoint every 3 d; last loop decision 2 d ago",
                     "The target by checkpoint", "+0.2% towards better"):
            self.assertIn(want, card)
        self.assertNotIn("<h2>Stages</h2>", card)

    def test_lower_is_better(self):
        import of_loops
        t0 = of_model.epoch("2026-11-01T00:00Z")
        tr = of_loops.checkpoint_trend([[t0 + 3600, 41, "gate", "h"], [t0 + 4 * 86400, 35, "gate", "h"]], t0,
                                       t0 + 5 * 86400, 3, "lower")
        self.assertEqual((tr["change"], tr["pct"]), (6, round(6 / 41, 4)))


class GoalTreeTest(unittest.TestCase):
    """The goal tree (docs/registry.md, Goals, of_architect 2026-11-12; hand-over 3ed608c0): goals in rank order with
    their sub-goals, each with its measure, target, owner, works, doers, open asks and progress; the conditions beside
    the tree, a breach above progress; the works with no goal apart."""
    NOW = "2026-11-08T00:00Z"
    GOALS = {"g-rev": {"title": "Revenue", "rank": 1, "measure": "USD a week", "owner": "colleague", "decided": "a1"},
             "g-orders": {"parent": "g-rev", "title": "Orders", "rank": 2, "measure": "orders a day", "target": "300",
                          "decided": "a2", "drives": "revenue = orders x order value"},
             "g-aov": {"parent": "g-rev", "title": "Order value", "rank": 1, "measure": "USD per order", "target": "40",
                       "owner": "bot_operator", "decided": "a2"},
             "g-old": {"title": "Old goal", "rank": 2, "measure": "m", "state": "dropped", "decided": "a0"},
             "g-orphan": {"parent": "g-old", "title": "Left over", "rank": 1, "measure": "m", "target": "t", "decided": "a0"},
             "g-loop-a": {"parent": "g-loop-b", "title": "A", "measure": "m", "target": "t"},
             "g-loop-b": {"parent": "g-loop-a", "title": "B", "measure": "m", "target": "t"}}
    CONDITIONS = {"c-asks": {"title": "Answers stay quick", "measure": "agent-hours waited", "level": "<= 1",
                             "metric": "agent_hours_waited", "decided": "a3"},
                  "c-tax": {"title": "No dated duty missed", "measure": "duties", "level": "none missed", "under": "g-rev"}}

    def doc(self):
        return dict(DOC, goals=self.GOALS, conditions=self.CONDITIONS)

    def work(self, wid, goal=None, condition=None, doers=("bot_search",), state="active", progress=1, waits=()):
        return {"id": wid, "title": wid, "kind": "project", "goal": goal, "condition": condition, "doers": list(doers),
                "state": state, "progress_7d": progress, "last_progress": of_model.epoch(self.NOW) - 3600, "waits": list(waits),
                "past_review": False, "systems": [], "issues": [], "doc": {}, "stages": [], "review": None}

    def works(self):
        ask = {"position": "bot_search", "kind": "waiting_owner", "on": "colleague", "since": "2026-11-07T00:00Z", "ask_id": "q1"}
        return [self.work("w-orders", "g-orders", waits=[ask]), self.work("w-orders2", "g-orders", doers=["k8s_keeper"], progress=2),
                self.work("w-aov", "g-aov", doers=["bot_operator"], state="quiet", progress=0),
                self.work("w-top", "g-rev", doers=["bot_operator"]), self.work("w-done", "g-orders", state="done"),
                self.work("w-tax", condition="c-tax", doers=["k8s_keeper"]), self.work("w-loose"),
                self.work("w-ghost", "g-nowhere"), self.work("w-old", state="parked")]

    def test_the_model_reads_goals_and_conditions(self):
        m = of_model.build(self.doc(), [], at=self.NOW)
        g, c = m["goals"], m["conditions"]
        self.assertEqual((g["g-orders"]["owner"], g["g-orders"]["owner_from"]), ("colleague", "g-rev"))   # its parent's
        self.assertEqual((g["g-aov"]["owner"], g["g-aov"]["owner_from"]), ("bot_operator", "g-aov"))
        self.assertEqual(g["g-old"]["owner"], of_model.HUMAN)                                              # no owner up the tree
        self.assertEqual((c["c-tax"]["owner"], c["c-tax"]["under"]), ("colleague", "g-rev"))
        self.assertEqual((c["c-asks"]["owner"], c["c-asks"]["under"]), (of_model.HUMAN, None))
        self.assertIsNone(of_model.goals_of({"goals": {"x": {"parent": "nope"}}})["x"]["parent"])        # a dangling parent: a root

    def test_the_tree_in_rank_order_with_its_rollup(self):
        import of_works
        m = of_model.build(self.doc(), [], at=self.NOW)
        t = of_works.goal_tree(m, self.works())
        self.assertEqual([n["id"] for n in t["roots"]], ["g-rev", "g-old", "g-loop-a"])   # by rank; a cycle last
        rev = t["roots"][0]
        self.assertEqual([c["id"] for c in rev["children"]], ["g-aov", "g-orders"])        # rank 1 before rank 2
        self.assertEqual([w["id"] for w in rev["works"]], ["w-top"])
        self.assertIn("1 work on a goal with sub-goals: each belongs on the sub-goal it moves", rev["notes"])
        r = rev["rollup"]
        self.assertEqual((r["works"], r["open"], r["asks"], r["on_owner"], r["progress_7d"]), (5, 4, 1, 1, 4))
        self.assertEqual(r["doers"], ["bot_operator", "bot_search", "k8s_keeper"])
        self.assertEqual(r["states"], {"active": 3, "quiet": 1, "done": 1})
        self.assertEqual(t["roots"][1]["children"][0]["notes"], ["active under a goal that is achieved or dropped"])
        self.assertIn("its parents form a cycle: no root goal reaches it", t["roots"][2]["notes"])
        self.assertEqual([w["id"] for w in t["loose"]], ["w-loose", "w-ghost", "w-old"])
        self.assertEqual(t["unknown"], [("w-ghost", "g-nowhere")])
        self.assertEqual({c["id"]: c["rollup"]["open"] for c in t["conditions"]}, {"c-asks": 0, "c-tax": 1})
        unit = of_works.goal_tree(m, [w for w in self.works() if "bot_operator" in w["doers"]], keep={"bot_operator"})
        self.assertEqual([n["id"] for n in unit["roots"]], ["g-rev"])                       # its branches and their ancestors
        self.assertEqual([c["id"] for c in unit["roots"][0]["children"]], ["g-aov"])
        self.assertEqual(unit["conditions"], [])

    def test_a_work_ask_belongs_to_the_work_it_names(self):
        import of_works
        q = ev("q1", "2026-11-07T00:00Z", "of.agent_question", "s-search",
               {"source": "declared", "question": "which bucket?", "work": "w-b", "to": "founder"}, position="bot_search")
        m = of_model.build(DOC, [q], at=self.NOW)
        a = [{"position": "bot_search", "kind": "waiting_owner", "on": "founder", "since": "2026-11-07T00:00Z", "ask_id": "eq1"},
             {"position": "bot_search", "kind": "waiting_peer", "on": "k8s_keeper", "since": "2026-11-07T01:00Z", "ask_id": None}]
        ws = [dict(self.work("w-a"), source="registry/positions.yaml", match={}, prs=[]),
              dict(self.work("w-b", doers=["k8s_keeper"]), source="registry/positions.yaml", match={}, prs=[])]
        got = {w["id"]: w for w in of_works.evidence(m, [q], ws, of_model.epoch(self.NOW), attention=a)}
        self.assertEqual([x["ask_id"] for x in got["w-a"]["waits"]], [None])     # its asker's other work keeps only the rest
        self.assertEqual([x["ask_id"] for x in got["w-b"]["waits"]], ["eq1"])    # the ask names w-b, whoever asked

    def test_the_page(self):
        from unittest import mock
        import of_works
        now = of_model.epoch(self.NOW)
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now, d.rows, d.unit = ["acme"], "acme", now, [], None
        d.a, d.b = now - 7 * 86400, now
        d.compute(of_model.build(self.doc(), [], at=now, org="acme", rev="x", window_h=168), None)
        d.owner = dict(d.owner, agent_hours_waited=2.5)                           # the condition's reading: above its level
        import of_spend
        sums = {"month": "2026-11", "computed_at": now, "complete": True,
                "orgs": {"acme": {"goals": {"g-rev": {"total": {"fresh": 2500000, "cost_usd": 1234.5, "responses": 9},
                                                       "forecast": {"cost_usd": 99999.0}}},
                                  "conditions": {"c-asks": {"total": {"fresh": 4000, "cost_usd": 7.2, "responses": 1}}}}}}
        with mock.patch.object(of_studio, "works_of", return_value=[]):
            with mock.patch.object(of_spend, "load", return_value=None):
                self.assertIn("no sums for this month yet", of_studio.view_goals(d))
            with mock.patch.dict(sys.modules, {"of_spend": None}):   # of-server's image has no of_spend
                self.assertIn("this host does not count spend", of_studio.view_goals(d))
            with mock.patch.object(of_spend, "load", return_value=dict(sums, month="2026-10")):   # another month: none
                self.assertIsNone(of_studio.goal_spend(d))
        with mock.patch.object(of_studio, "works_of", return_value=self.works()), mock.patch.object(of_spend, "load", return_value=sums):
            html = of_studio.view_goals(d)
        # this month's spend/usage per node, a reading: no budget, share or forecast (docs/registry.md, Goals, "Spend per goal")
        # Legacy v1 sums (no billing metadata) never claim API list prices as bare cash spend.
        for want in ("<th>Usage this month</th>", "2.5M fresh<div class=\"src\">$1,234 list equiv", "$7 list equiv", ">0</td>",
                     "Usage this month (2026-11"):
            self.assertIn(want, html)
        self.assertNotIn("99,999", html)
        self.assertNotIn("budget</", html)
        self.assertLess(html.index("A condition is breached"), html.index('<section class="tiles">'))    # above progress
        for want in ("1. <b>Revenue</b>", "decided a1", "drives: revenue = orders x order value", "target 300",
                     "colleague <span class=\"sub\">from g-rev</span>", "3 works on this goal", "1 on an owner",
                     "flag breach", "now 2.5", "none missed", "Works with no goal: 2 open",
                     "<code>w-ghost</code> → <code>g-nowhere</code>", "its parents form a cycle"):
            self.assertIn(want, html)
        self.assertLess(html.index("<b>Order value</b>"), html.index("<b>Orders</b>"))
        self.assertIn('href="/studio/goals', of_studio.page(d, "goals", html))
        self.assertEqual((of_studio.level_breached("<= 1", 2.5), of_studio.level_breached(">= 99.5%", 99.9),
                          of_studio.level_breached("none missed", 3), of_studio.level_breached("<= 1", None)), (True, False, None, None))
        # a level in percent against a share (PR 78 review, of_review): 0.97 is 97%, not a breach of >= 95%
        self.assertEqual((of_studio.level_breached(">= 95%", 0.97), of_studio.level_breached(">= 95%", 0.9),
                          of_studio.level_breached("<= 5%", 0.02), of_studio.level_breached(">= 95%", 96.0)), (False, True, False, False))
        self.assertIsNone(of_studio.metric_reading(d, "orders per day, from the shop's database"))   # prose names no measure
        # of works: the same tree in the terminal, and as JSON
        import contextlib
        import io
        import json
        import of_studio_cli
        t = of_works.goal_tree(d.full, self.works())
        for as_json in (False, True):
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf), mock.patch.object(of_spend, "load", return_value=sums):
                of_studio_cli._goal_tree_out(d, t, as_json)
            out = buf.getvalue()
            if as_json:
                j = json.loads(out)
                self.assertEqual(j["goals"][0]["spend_month"], {"fresh": 2500000, "cost_usd": 1234.5, "responses": 9})
                self.assertEqual(j["goals"][0]["children"][0]["spend_month"]["cost_usd"], 0.0)
                self.assertEqual(j["spend"]["month"], "2026-11")
                self.assertEqual([c["id"] for c in j["goals"][0]["children"]], ["g-aov", "g-orders"])
                self.assertEqual((j["conditions"][0]["id"], j["conditions"][0]["breached"]), ("c-asks", True))
                self.assertEqual(j["no_goal"], ["w-loose", "w-ghost"])
            else:
                self.assertTrue(out.startswith("BREACHED  c-asks: Answers stay quick: level <= 1, now 2.5"))
                for want in ("  1. g-rev: Revenue  (owner colleague)", "    1. g-aov: Order value  (owner bot_operator)",
                             "measure: orders a day; target 300", "4 open of 5 works; doers bot_operator, bot_search, k8s_keeper, "
                             "1 open ask (1 on an owner); 4 progress marks in 7 d", "! active under a goal that is achieved or dropped",
                             "Works with no goal: 2 open (w-loose, w-ghost)", "now no metric",
                             "usage this month: 2.5M fresh tokens ($1,234 API list equiv; billing unknown)",
                             "usage this month: 4k fresh tokens ($7 API list equiv; billing unknown)"):
                    self.assertIn(want, out)
        with mock.patch.object(of_studio, "works_of", return_value=[]):
            d.full = dict(d.full, goals={}, conditions={})
            self.assertIn("No goals in this organization", of_studio.view_goals(d))

    def test_subscription_goals_never_display_phantom_api_dollar_spend(self):
        import contextlib
        import io
        from unittest import mock
        import of_spend
        import of_studio_cli
        import of_works
        now = of_model.epoch(self.NOW)
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now, d.rows, d.unit = ["acme"], "acme", now, [], None
        d.full = self.doc()
        d.a, d.b = now - 7 * 86400, now
        d.compute(of_model.build(self.doc(), [], at=now, org="acme", rev="x", window_h=168), None)
        d.owner = dict(d.owner, agent_hours_waited=0.5)
        sub_sums = {
            "v": 2, "month": "2026-11", "computed_at": now, "complete": True,
            "billing": {"mode": "subscription", "subscription_accounts": 7, "api_accounts": 0, "unknown_accounts": 0,
                        "subscription_priced_accounts": 0, "subscription_monthly_usd": None,
                        "all_subscriptions_priced": False},
            "total": {"fresh": 3_000_000_000, "cost_usd": 0.0, "api_cost_usd": 0.0, "list_cost_usd": 80000.0,
                      "subscription_list_usd": 80000.0, "subscription_usd": 0.0, "subscription_unpriced_list_usd": 80000.0,
                      "unknown_list_usd": 0.0, "responses": 1000, "outside_fresh": 0, "outside_runs": 0},
            "orgs": {"acme": {
                "goals": {"g-rev": {"total": {"fresh": 926_000_000, "cost_usd": 0.0, "api_cost_usd": 0.0,
                                              "list_cost_usd": 20000.0, "subscription_list_usd": 20000.0,
                                              "subscription_usd": 0.0, "subscription_unpriced_list_usd": 20000.0,
                                              "unknown_list_usd": 0.0, "responses": 500,
                                              "outside_fresh": 16_200_000, "outside_runs": 108}}},
                "conditions": {"c-asks": {"total": {"fresh": 4000, "cost_usd": 0.0, "api_cost_usd": 0.0,
                                                    "list_cost_usd": 8.0, "subscription_list_usd": 8.0,
                                                    "subscription_usd": 0.0, "subscription_unpriced_list_usd": 8.0,
                                                    "unknown_list_usd": 0.0, "responses": 1,
                                                    "outside_fresh": 0, "outside_runs": 0}}}}}}
        t = of_works.goal_tree(d.full, self.works())
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), mock.patch.object(of_spend, "load", return_value=sub_sums):
            of_studio_cli._goal_tree_out(d, t, False)
        out = buf.getvalue()
        self.assertNotIn("spend this month: $20,000", out)
        self.assertIn("usage this month: 926.0M fresh tokens (+ 16.2M outside), 25.0% of sub usage "
                      "(flat subscription; $20,000 API list equiv)", out)
        with mock.patch.object(of_studio, "works_of", return_value=self.works()), \
                mock.patch.object(of_spend, "load", return_value=sub_sums):
            html = of_studio.view_goals(d)
        self.assertIn("<th>Usage this month</th>", html)
        self.assertIn("926.0M fresh", html)
        self.assertIn("$20,000 list equiv", html)
        self.assertNotIn('<td class="num">$20,000', html)
        # Priced subscriptions show real allocated seat share
        priced = dict(sub_sums, billing=dict(sub_sums["billing"], subscription_priced_accounts=7,
                                             subscription_monthly_usd=1400.0, all_subscriptions_priced=True))
        priced["orgs"] = {"acme": {
            "goals": {"g-rev": {"total": dict(sub_sums["orgs"]["acme"]["goals"]["g-rev"]["total"],
                                              cost_usd=350.0, subscription_usd=350.0,
                                              subscription_unpriced_list_usd=0.0)}},
            "conditions": {}}}
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), mock.patch.object(of_spend, "load", return_value=priced):
            of_studio_cli._goal_tree_out(d, t, False)
        self.assertIn("spend this month: $350 sub share, 926.0M fresh tokens (+ 16.2M outside) "
                      "($20,000 API list equiv)", buf.getvalue())


class EscalationsFromCacheTest(unittest.TestCase):
    """`of model escalations` (the pulse, every 5 minutes) reads what the page cache's render computed instead of the
    9-day log, which a user organization's copy could not read within the pulse's 60 s (2026-11-14)."""

    def test_the_render_writes_and_the_command_reads(self):
        import contextlib
        import io
        import types
        from unittest import mock
        import of_studio_cli
        fired = {"delegation": "del-1", "unit": "platform", "to_owner": "plat_owner", "from_owner": "founder",
                 "condition": "issue.severity >= high", "status": "fired", "evidence": ["i-1"]}
        quiet = dict(fired, condition="budget_used > 80%", status="quiet", evidence=[])
        old = dict(fired, evidence=["i-0"])
        d = types.SimpleNamespace(org="acme", now=time.time(), rows=[], diagnosis={"issues": []},
                                  full={"org_units": {"platform": {"delegation": {"id": "del-1"}}}})
        with mock.patch.object(of_studio, "budget_used", return_value={}) as bu, \
                mock.patch.object(of_studio.of_diagnose, "escalations", return_value=[fired, quiet, old]):
            self.assertEqual(of_studio.write_escalations(d), 1)
        self.assertTrue(bu.call_args.kwargs["refresh_usage"])                     # the usage is read incrementally here
        self.assertEqual(of_studio.write_escalations(types.SimpleNamespace(org="x", full={"org_units": {}})), 0)
        emitted = []
        args = types.SimpleNamespace(org="acme", write=True, json=False, fresh=False, at=None)
        no_render = mock.patch.object(of_studio, "last_render", return_value=None)   # no other test's .rendered
        no_render.start()
        self.addCleanup(no_render.stop)
        with mock.patch.object(of_studio_cli, "_org", return_value={"name": "acme", "repo": "/nonexistent"}), \
                mock.patch.object(of_studio_cli, "_escalations_told", return_value={("del-1", "issue.severity >= high"): {"i-0"}}), \
                mock.patch.object(of_studio_cli, "_rows", side_effect=AssertionError("the log is not read")), \
                mock.patch("of_events.emit", side_effect=lambda *a, **k: emitted.append((a, k))), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            of_studio_cli.cmd_escalations(args)
        self.assertEqual([(a[1]["condition"], a[1]["evidence"]) for a, _ in emitted], [("issue.severity >= high", ["i-1"])])
        self.assertIn("written: 1", out.getvalue())
        # a file the renders no longer replace: nothing is done, and the log is still not read
        with mock.patch.object(of_studio_cli, "_org", return_value={"name": "acme", "repo": "/nonexistent"}), \
                mock.patch.object(of_studio_cli, "_rows", side_effect=AssertionError("the log is not read")), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            esc, age, why = of_studio.read_escalations("acme", time.time() + of_studio.RENDERS_DUE_S + 60)
            self.assertIsNone(esc)
            self.assertGreater(age, of_studio.RENDERS_DUE_S)
            self.assertIn("no render has ended for 132 min", why)
            stale = (None, 6200.0, "no render has ended for 103 min")
            with mock.patch.object(of_studio, "read_escalations", return_value=stale), \
                    mock.patch("of_events.emit") as emit, mock.patch.object(of_studio_cli, "_tell") as tell:
                of_studio_cli.cmd_escalations(args)
                of_studio_cli.cmd_escalations(args)                               # the same episode: said once
        self.assertIn("(no render has ended for 103 min; the file is 103 min old); nothing done", out.getvalue())
        self.assertEqual([c.args[0] for c in emit.call_args_list], ["escalations_stale"])
        self.assertEqual(emit.call_args.args[1]["age_s"], 6200)
        self.assertEqual(emit.call_args.args[1]["why"], "no render has ended for 103 min")
        self.assertEqual(tell.call_count, 1)
        self.assertEqual(tell.call_args.args[0], "of_studio")
        self.assertIn("acme are 103 min old: no render has ended for 103 min, so", tell.call_args.args[1])
        self.assertIn("of model escalations --org acme --fresh --write", tell.call_args.args[1])
        # a render wrote them again: the episode ends, and the next stale read is told again
        with mock.patch.object(of_studio_cli, "_org", return_value={"name": "acme", "repo": "/nonexistent"}), \
                mock.patch.object(of_studio_cli, "_escalations_told", return_value={}), \
                mock.patch("of_events.emit"), contextlib.redirect_stdout(io.StringIO()):
            of_studio_cli.cmd_escalations(args)
            with mock.patch.object(of_studio, "read_escalations", return_value=(None, None, "none written yet")), \
                    mock.patch.object(of_studio_cli, "_tell") as tell:
                of_studio_cli.cmd_escalations(args)
        self.assertIn("acme are missing", tell.call_args.args[1])

    def test_an_old_file_is_stale_only_when_the_renders_did_not_replace_it(self):
        """not_latest: an hour-old file is the latest while renders run slow (2026-11-22: notes at 61 to 65 min with
        no fault, renders of 727 to 1657 s); it is stale when the last render began after it and did not write it, or
        when no render has ended for RENDERS_DUE_S (renders time out, stop or do not start)."""
        from unittest import mock
        t = 1795000000.0
        rendered = lambda end, wall: (lambda started=False: end - wall if started else end)
        cases = [  # (file computed at, last render's end and wall, now) -> why, or None
            (t, (t + 1500, 1520), t + 1500 + 2400 + 1200, None),                 # a slow cadence, 85 min old: latest
            (t, (t - 100, 1600), t + 3700, None),                                # a render running long, no fault yet
            (t, (t + 900, 800), t + 1000, "the last render, ended"),              # began after the file, did not write
            (t, (t - 60, 1200), t + of_studio.RENDERS_DUE_S + 60, "no render has ended for 132 min"),
            (t, None, t + of_studio.RENDERS_DUE_S + 60, "no render has ended for 132 min"),   # never a .rendered
        ]
        for at, render, now, want in cases:
            last = rendered(*render) if render else (lambda started=False: None)
            with mock.patch.object(of_studio, "last_render", side_effect=last):
                why = of_studio.not_latest(at, now)
            if want is None:
                self.assertIsNone(why, (render, now - at))
            else:
                self.assertIn(want, why or "", (render, now - at))
        self.assertEqual(of_studio.RENDERS_DUE_S, 3600 + 600 + 3600 + 60)

    def test_fresh_reads_what_was_told_and_an_unreadable_store_records_nothing(self):
        """--fresh reads what was escalated over ESCALATION_KEEP_S, as the pulse's pass does, not its 9 days of rows;
        a store that cannot be read means unknown, so nothing is recorded on that pass (of_review on PR 522)."""
        import contextlib
        import io
        import sqlite3
        import types
        from unittest import mock
        import of_store
        import of_studio_cli
        fired = {"delegation": "del-1", "unit": "platform", "to_owner": "plat_owner", "from_owner": "founder",
                 "condition": "issue.severity >= high", "status": "fired", "evidence": ["i-1", "i-2"]}

        def run(told, fresh):
            emitted = []
            args = types.SimpleNamespace(org="acme", write=True, json=False, fresh=fresh, at=None)
            with mock.patch.object(of_studio_cli, "_org", return_value={"name": "acme", "repo": "/nonexistent", "paths": []}), \
                    mock.patch.object(of_studio_cli, "_escalations_told", return_value=told) as t, \
                    mock.patch.object(of_studio_cli, "_rows", return_value=[]), \
                    mock.patch.object(of_studio_cli, "_model", return_value=(None, {}, [])), \
                    mock.patch.object(of_studio_cli.of_diagnose, "diagnose", return_value={"issues": []}), \
                    mock.patch.object(of_studio_cli.of_diagnose, "escalations", return_value=[fired]), \
                    mock.patch.object(of_studio, "budget_used", return_value={}), \
                    mock.patch.object(of_studio, "read_escalations", return_value=([fired], 60.0, None)), \
                    mock.patch.object(of_studio_cli, "_escalations_stale"), \
                    mock.patch("of_events.emit", side_effect=lambda *a, **k: emitted.append(a[1]["evidence"])), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
                of_studio_cli.cmd_escalations(args)
            self.assertEqual(t.call_args.args[0], "acme")
            return emitted, err.getvalue()

        for fresh in (True, False):
            self.assertEqual(run({("del-1", "issue.severity >= high"): {"i-1", "i-2"}}, fresh)[0], [])
            self.assertEqual(run({("del-1", "issue.severity >= high"): {"i-1"}}, fresh)[0], [["i-2"]])
            emitted, err = run(None, fresh)
            self.assertEqual(emitted, [])
            self.assertIn("nothing recorded on this pass", err)
        with mock.patch.object(of_store, "connect", side_effect=sqlite3.OperationalError("database is locked")):
            self.assertIsNone(of_studio_cli._escalations_told("acme"))


class AsksViewTest(unittest.TestCase):
    """Studio's asks come from the listener's asks view (of_asks.current_asks), never a projection of the page's rows
    (organic-framework-build reports/of-log-readers-2026-11-14.md 3.2, the founder's goal of 2026-11-14)."""

    def ask(self, i, ts, sid, state="open", closed_at=None, org="acme", **kw):
        return dict({"event_id": f"q{i}", "ts": ts, "session_id": sid, "position": None, "kind": "question (heuristic)",
                     "text": f"ask {i}?", "state": state, "closed_by": None, "closed_at": closed_at, "n_options": 0,
                     "org": org}, **kw)

    def view(self):
        return {"cursor": 9, "age_s": 0.0, "late": False, "asks": [
            self.ask(1, "2026-11-06T10:00:00.000Z", "s-op", "answered", "2026-11-06T12:00:00.000Z"),
            self.ask(2, "2026-11-06T10:30:00.000Z", "s-k8s"),
            self.ask(3, "2026-11-06T10:40:00.000Z", "s-op", "not_a_question", "2026-11-06T10:41:00.000Z"),
            self.ask(4, "2026-11-06T10:50:00.000Z", None, position="colleague", source="escalated", to="founder",
                     escalated_from="q2", from_position="k8s_keeper", topic_key="t4", kind="question (declared)"),
            self.ask(5, "2026-11-06T10:55:00.000Z", "s-op", org="beta"),
            self.ask(6, "2026-11-06T10:56:00.000Z", "s-op", org=None),
            self.ask(7, "2026-11-06T10:57:00.000Z", "s-op", org=None),
            self.ask(8, "2026-11-06T10:58:00.000Z", "s-op", topic_key="t8", source="declared", kind="question (declared)")]}

    def rows(self, end):
        return [ev(1, "2026-11-06T09:00:00.000Z", "of.turn_end", "s-op"), ev(2, end, "of.turn_end", "s-op"),
                dict(ev(3, "2026-11-06T10:57:00.000Z", "of.agent_question", "s-op"), event_id="q7")]

    def test_asks_are_the_views_as_they_stood_when_the_rows_end(self):
        from unittest import mock
        m = of_model.build(DOC, [], at="2026-11-06T13:00Z", org="acme")
        rows = self.rows("2026-11-06T10:59:00.000Z")
        M.attach_asks_view(m, rows, self.view())
        self.assertEqual([a["event_id"] for a in m["asks_view"]["asks"]], ["q1", "q2", "q3", "q4", "q7", "q8"])
        with mock.patch.object(M.of_asks, "project", side_effect=AssertionError("asks are not projected")):
            founder = {k["event_id"]: k for k in M.asks_of(m, rows)}
            self.assertEqual(sorted(founder), ["q1", "q4", "q7", "q8"])        # q3: the judge's no; q2: the colleague's
            self.assertEqual((founder["q1"]["state"], founder["q1"]["closed_at"]), ("open", None))   # answered later
            self.assertEqual(founder["q1"]["position"], "bot_operator")        # the holder session names it
            self.assertEqual((founder["q4"]["position"], founder["q4"]["escalated_by"]), ("k8s_keeper", "colleague"))
            self.assertEqual([k["event_id"] for k in M.asks_of(m, rows, "colleague")], ["q2"])
            later = self.rows("2026-11-06T13:00:00.000Z")
            self.assertEqual({k["event_id"]: k["state"] for k in M.asks_of(m, later)}["q1"], "answered")
            early = [r for r in rows if r["ts"] < "2026-11-06T10:00:00"]
            self.assertEqual(M.asks_of(m, early), [])                           # raised after the rows end
            founder["q1"]["state"] = "changed"                                  # each caller gets its own copies
            self.assertEqual({k["event_id"]: k["state"] for k in M.asks_of(m, rows)}["q1"], "open")
            o = M.owner(m, rows, "2026-11-06T09:00Z", "2026-11-06T11:00Z")
            self.assertEqual((o["arrivals"], o["open_at_end"]), (4, 4))
            self.assertEqual(o["owner_share_of_human_asks"], 0.8)               # 4 of the 5 raised: q2 is the colleague's
            att = {x["position"]: x for x in M.attention(m, rows, of_model.epoch("2026-11-06T11:00Z"))}
            self.assertIn("bot_operator", att)
            self.assertNotEqual(att["bot_operator"]["ask_id"], "q8")            # a declared ask is step 1's, from the rows

    def test_no_view_projects_the_rows_as_before(self):
        m = of_model.build(DOC, [], at="2026-11-06T13:00Z", org="acme")
        self.assertIs(M.attach_asks_view(m, [], None), m)
        self.assertNotIn("asks_view", m)
        rows = [ev(1, "2026-11-06T10:00:00Z", "of.agent_question", "s-op", {"question": "Ship it?"}),
                ev(2, "2026-11-06T10:01:00Z", "of.turn_end", "s-op")]
        self.assertEqual([k["event_id"] for k in M.asks_of(m, rows)], ["e1"])

    def test_view_asks_reads_the_view_and_names_orgs_and_askers(self):
        import json, tempfile, of_store
        with tempfile.TemporaryDirectory() as d:
            conn = of_store.connect(os.path.join(d, "of.db"))
            conn.executescript("CREATE TABLE view_asks (event_id TEXT PRIMARY KEY, ts TEXT, org TEXT, ask TEXT);"
                               "CREATE TABLE IF NOT EXISTS listener_meta (key TEXT PRIMARY KEY, value TEXT);")
            put = lambda i, ts, name, org, pl: conn.execute(
                "INSERT INTO event (event_id, ts, name, session_id, org, source, payload, record) VALUES (?,?,?,?,?,?,?,?)",
                (i, ts, name, "s-1", org, "of", json.dumps(pl), "{}"))
            put("q1", "2026-11-06T10:00:00.000Z", "of.agent_question", "acme", {"source": "escalated", "from_position": "k8s_keeper"})
            a1 = self.ask(1, "2026-11-06T10:00:00.000Z", "s-1", source="escalated")
            a1.pop("org")
            conn.execute("INSERT INTO view_asks VALUES (?,?,?,?)", ("q1", a1["ts"], "acme", json.dumps(a1)))
            rowid = conn.execute("SELECT max(rowid) FROM event").fetchone()[0]
            conn.execute("INSERT INTO listener_meta VALUES (?, ?)", (M.of_asks.FOLD_KEY, json.dumps({"rowid": rowid})))
            conn.commit()
            v = M.view_asks(conn)
            self.assertEqual((v["late"], v["cursor"]), (False, rowid))
            self.assertEqual([(a["event_id"], a["org"], a["from_position"]) for a in v["asks"]], [("q1", "acme", "k8s_keeper")])
            # an ask filed after the view's mark is folded from the log's tail, with the org of its event
            put("q2", "2026-11-06T10:05:00.000Z", "of.agent_question", "beta",
                {"source": "declared", "detected_by": "declared", "question": "Ship it?", "topic_key": "t"})
            conn.commit()
            v = M.view_asks(conn)
            self.assertEqual({a["event_id"]: a["org"] for a in v["asks"]}, {"q1": "acme", "q2": "beta"})
            conn.execute("DELETE FROM listener_meta")
            conn.execute("DELETE FROM view_asks")
            conn.commit()
            self.assertIsNone(M.view_asks(conn))                                  # no view: callers project
            conn.close()

    def test_the_ask_ids_under_confirmed_come_from_the_view(self):
        import types
        import of_studio_cli
        from unittest import mock
        d = types.SimpleNamespace(_loaded=True, _source=None, asks_view=self.view())
        self.assertEqual(of_studio.Data.ask_ids(d), {f"q{i}" for i in range(1, 9)})
        self.assertIsNone(of_studio.Data.ask_ids(types.SimpleNamespace(_loaded=True, _source=None, asks_view=None)))
        with mock.patch.object(M, "view_asks", return_value=self.view()):
            self.assertIn("q4", of_studio_cli._ask_ids())
        with mock.patch.object(M, "view_asks", return_value=None):
            self.assertIsNone(of_studio_cli._ask_ids())
        self.assertIn(" · asks from the listener's view, 12 min behind",
                      of_studio.asks_note(types.SimpleNamespace(asks_view={"late": True, "age_s": 720})))
        self.assertEqual(of_studio.asks_note(types.SimpleNamespace(asks_view=None)), "")

    def test_an_issue_is_escalated_once(self):
        """A record names only issues no earlier record of its delegation and condition named, and a budget once a
        month: a set that only shrank, or kept an escalated issue, files nothing (of_field-analyst's replay, msg
        01a20395-2ead: one unit's 9 records and 6 founder copies in two days around one issue)."""
        import json, tempfile, of_store
        import of_studio_cli
        from unittest import mock
        hi, bud = "issue.severity >= high", "budget_used > 80%"
        x = lambda ev, d="del-1", c=hi: {"delegation": d, "condition": c, "status": "fired", "evidence": ev}
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"OF_DB": os.path.join(d, "of.db")}):
            conn = of_store.connect()
            put = lambda i, ts, pl, org="acme": conn.execute(
                "INSERT INTO event (event_id, ts, name, org, source, payload, record) VALUES (?,?,?,?,?,?,?)",
                (i, ts, "of.escalation_due", org, "of", json.dumps(pl), "{}"))
            put("e1", "2026-11-18T14:11:00.000Z", x(["a", "b", "c", "d"]))
            put("e2", "2026-11-11T13:11:00.000Z", x(["80.0% of 100,000,000 tokens this month"], c=bud))
            put("e3", "2026-08-01T00:00:00.000Z", x(["z"]))                          # past ESCALATION_KEEP_S
            put("e4", "2026-11-18T14:11:00.000Z", x(["e"]), org="beta")              # another organization's
            conn.commit()
            conn.close()
            told = of_studio_cli._escalations_told("acme", of_model.epoch("2026-11-22T12:00Z"))
        self.assertEqual(told, {("del-1", hi): {"a", "b", "c", "d"}, ("del-1", bud): {"month:2026-11"}})
        at = "2026-11-22T12:00:00Z"
        esc = lambda ev, **kw: of_studio_cli._to_escalate(x(ev, **kw), told, at)
        self.assertIsNone(esc(["a", "b", "d"]))                                     # only smaller
        self.assertIsNone(esc(["a"]))
        self.assertEqual(esc(["a", "d", "f"]), ["f"])                               # the new one alone
        self.assertEqual(esc(["e", "z"]), ["e", "z"])                               # another org's, or past the window
        self.assertEqual(esc(["a"], d="del-2"), ["a"])                              # another delegation
        self.assertIsNone(esc(["86.0% of 100,000,000 tokens this month"], c=bud))   # the budget, the same month
        self.assertEqual(of_studio_cli._to_escalate(x(["5.0% of 100,000,000 tokens this month"], c=bud), told,
                                                    "2026-12-01T00:05:00Z"), ["5.0% of 100,000,000 tokens this month"])
        self.assertIsNone(of_studio_cli._to_escalate(dict(x(["f"]), status="quiet"), told, at))
        # the replayed unit's sets, one after the other: 3 records where 9 were written
        sets = [["g"], ["a", "b", "c", "d"], ["a", "c", "d"], ["a", "d"], ["a"], ["a", "f", "d"], ["a", "f"]]
        records, written = [], []
        for ev in sets:
            new = of_studio_cli._to_escalate(x(ev), of_studio_cli._told(records, "acme"), at)
            if new:
                written.append(new)
                records.append((at, x(new), "acme"))
        self.assertEqual(written, [["g"], ["a", "b", "c", "d"], ["f"]])
        self.assertEqual(of_studio_cli.escalation_id("acme", x(["f"])), of_studio_cli.escalation_id("acme", x(["f"])))
        self.assertNotEqual(of_studio_cli.escalation_id("acme", x(["f"])), of_studio_cli.escalation_id("beta", x(["f"])))


class HealthTabTest(unittest.TestCase):
    """Studio's Health tab and the person's card (docs/health.md §3; of_architect's hand-over f06e0eb7): both read the
    state `of health run` writes, never the log or the page cache."""

    NOW = 1794700000.0

    def state(self, **over):
        import of_studio_health as H
        at = H.iso(self.NOW - 30)
        checks = {
            "server.health": {"value": 0.17, "limit": [2.0, 20.0], "state": "ok", "owner": "of_server", "since": H.iso(self.NOW - 3600)},
            "hooks.errors": {"value": 0.0, "limit": [0.01, 0.1], "state": "ok", "owner": "of_platform", "since": at,
                             "detail": "394 calls in 10 min"},
            "machine.memory": {"value": 0.898, "limit": [0.8, 0.95], "state": "degraded", "owner": "of_platform", "since": at},
            "machine.disk": {"value": 65.4, "limit": [25.0, 20.0], "state": "ok", "owner": "of_platform", "since": at},
            "view.age.asks": {"value": 1.0, "limit": [120.0, 600.0], "state": "ok", "owner": "of_platform", "since": at},
            "commit.smoke": {"value": "13de5170a7ce", "limit": None, "state": "ok", "owner": "of_platform", "since": at},
        }
        checks.update(over)
        return {"at": at, "checks": checks}

    def test_the_tab_lists_every_check_failed_first(self):
        import of_studio_health as H
        st = self.state(**{"relay.oldest": {"check": "relay.oldest", "value": 4000.0, "limit_degraded": 600.0,
                                            "limit_failed": 3600.0, "state": "failed", "owner": "of_server",
                                            "since": H.iso(self.NOW - 720)}})
        b = H.body(st, self.NOW)
        self.assertIn("1 failed · 1 degraded · 5 ok", b)
        order = [b.index(c) for c in ("relay.oldest", "machine.memory", "commit.smoke", "server.health")]
        self.assertEqual(order, sorted(order))                                   # failed, degraded, then ok by name
        for text in ("over 10 min / over 60 min", "66 min", "12 min", "89.8%", "65.4 GiB free", "under 25.0 GiB free",
                     "0.17 s", "394 calls in 10 min", "of_server"):
            self.assertIn(text, b)
        self.assertNotIn("Not in this machine", b)
        self.assertNotIn("stopped", b)
        self.assertEqual(b.count('class="yours"'), 6)                            # five checks and the legend
        self.assertIn("relay.oldest", H.body(self.state(), self.NOW).split("Not in this machine's state yet:")[1][:40])
        old = H.body(self.state(), self.NOW + 600)
        self.assertIn("stopped", old)
        self.assertIn("10 min old", old)
        self.assertIn("of health install", H.body({}, self.NOW))

    def test_a_card_after_five_minutes_failed_that_closes_itself(self):
        """Only a check whose failure keeps its owner from being told brings the person a card (of_conductor,
        2026-11-17, message 01a1ea82-ce80); every other check goes to its owner only."""
        import json
        import tempfile
        import of_studio_health as H
        sent = []
        emit = lambda name, payload, **kw: sent.append((name, payload, kw)) or f"ev{len(sent)}"
        fail = lambda since, owner="of_server", value=25.0: {"value": value, "limit": [2.0, 20.0], "state": "failed",
                                                             "owner": owner, "since": H.iso(since)}
        self.assertEqual(set(H.UNTOLD), {"server.health", "relay.oldest"})
        self.assertLessEqual(set(H.UNTOLD), set(H.PERSON))
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "cards.json")
            st = self.state(**{"server.health": fail(self.NOW - 240),
                               "machine.memory": fail(self.NOW - 900, "of_platform", 0.99)})
            self.assertEqual(H.cards(st, self.NOW, emit, path), [])              # 4 minutes: not yet; memory: owner only
            for check in ("hooks.errors", "view.age.asks", "commit.smoke"):     # the person's work, but its owner is told
                self.assertEqual(H.cards(self.state(**{check: fail(self.NOW - 900, "of_platform")}), self.NOW, emit,
                                         path), [])
            self.assertEqual(sent, [])
            st = self.state(**{"server.health": fail(self.NOW - 301)})
            self.assertEqual(H.cards(st, self.NOW, emit, path), [("opened", "server.health", "ev1")])
            self.assertEqual(H.cards(st, self.NOW + 60, emit, path), [])         # one card per episode
            name, pl, kw = sent[0]
            self.assertEqual((name, pl["source"], pl["to"], pl["from_position"], pl["topic_key"], kw["position"]),
                             ("agent_question", "health", "owner", "of_studio", "health-server.health", "of_studio"))
            q = pl["questions"][0]["question"]
            for text in ("server.health", "for 5 min", "of_server", "go through of-server", "closes itself"):
                self.assertIn(text, q)
            self.assertIn("leave it to of_server", pl["questions"][0]["options"][0])
            st = self.state(**{"server.health": {"value": 0.2, "limit": [2.0, 20.0], "state": "ok", "owner": "of_server",
                                                 "since": H.iso(self.NOW + 100)}})
            self.assertEqual(H.cards(st, self.NOW + 120, emit, path), [("closed", "server.health", "ev1")])
            name, pl, _ = sent[-1]
            self.assertEqual((name, pl["ask_id"], pl["ask_ids"], pl["via"]), ("agent_question_answered", "ev1", ["ev1"], "health"))
            self.assertIn("server.health is ok again", pl["note"])
            self.assertEqual(H.cards(st, self.NOW + 180, emit, path), [])
            # a card filed before UNTOLD, for a check still failed: it closes at once, its owner told
            with open(path, "w") as fh:
                json.dump({"hooks.errors": {"event_id": "old", "from": "of_studio"}}, fh)
            st = self.state(**{"hooks.errors": fail(self.NOW - 900, "of_platform")})
            self.assertEqual(H.cards(st, self.NOW, emit, path), [("closed", "hooks.errors", "old")])
            self.assertIn("hooks.errors is told to its owner of_platform only", sent[-1][1]["note"])
            self.assertEqual(H.cards(st, self.NOW + 60, emit, path), [])
            # a check that leaves the state while its card is open: the card closes
            st = self.state(**{"relay.oldest": fail(self.NOW - 400)})
            nxt = f"ev{len(sent) + 1}"
            self.assertEqual(H.cards(st, self.NOW, emit, path), [("opened", "relay.oldest", nxt)])
            gone = self.state()
            self.assertEqual([x[:2] for x in H.cards(gone, self.NOW + 60, emit, path)], [("closed", "relay.oldest")])
            self.assertIn("no longer measured", sent[-1][1]["note"])
            # on a machine without the OF team's organization: filed in the machine's, with no sending position
            st = self.state(**{"server.health": fail(self.NOW - 400)})
            self.assertEqual([x[:2] for x in H.cards(st, self.NOW, emit, path, org="acme")], [("opened", "server.health")])
            name, pl, kw = sent[-1]
            self.assertEqual((pl["from_position"], kw["position"], kw["org"]), (None, None, "acme"))
            self.assertEqual([x[:2] for x in H.cards(self.state(), self.NOW + 60, emit, path)], [("closed", "server.health")])
            self.assertIsNone(sent[-1][2]["position"])
        with tempfile.TemporaryDirectory() as d:
            orgs = os.path.join(d, "orgs.yaml")
            with open(orgs, "w") as fh:
                fh.write("orgs:\n  - name: acme\n  - name: beta\n")
            self.assertEqual(H.card_org(orgs), "acme")
            with open(orgs, "w") as fh:
                fh.write(f"orgs:\n  - name: acme\n  - name: {H.TEAM_ORG}\n")
            self.assertEqual(H.card_org(orgs), H.TEAM_ORG)
            self.assertIsNone(H.card_org(os.path.join(d, "none.yaml")))

    def test_the_tab_is_live_and_the_tenants(self):
        import json
        import tempfile
        from unittest import mock
        import of_studio_health as H
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "health.json")
            with open(path, "w") as fh:
                json.dump(self.state(), fh)
            with mock.patch.object(H, "state_path", return_value=path), \
                    mock.patch.object(of_studio, "cached_page", side_effect=AssertionError("never from the cache")), \
                    mock.patch.object(of_studio, "Data", side_effect=AssertionError("no page data")):
                status, ctype, body = of_studio.handle("GET", "/studio/health", "", {"tenant": True})
                self.assertEqual(status, 200)
                self.assertIn(b'<table class="health">', body)
                self.assertIn(b"not from the page cache", body)
                self.assertIn(b'class="tab on" href="/studio/health', body)
                self.assertEqual(of_studio.handle("GET", "/studio/health", "", {"scope": "unit", "owner": "colleague"})[0], 403)
                out = os.path.join(d, "page.html")
                of_studio.write_file(out, view="health")
                with open(out) as fh:
                    self.assertIn("machine.memory", fh.read())
        self.assertIn("health", of_studio.LIVE_VIEWS)
        self.assertIn("health", dict(of_studio.VIEWS))


class StudioViewsTest(unittest.TestCase):
    """of_studio's fold views (bin/of_studio_views.py on bin/of_fold.py): the PRs' latest states, the applied diffs and
    the loop events come from the listener's views, not the log's whole history of those names."""

    def ev(self, rowid, name, ts, payload, org="acme"):
        return {"rowid": rowid, "event_id": f"x{rowid}", "ts": ts, "name": name, "session_id": "s-op",
                "position": "bot_operator", "source": "of", "org": org, "payload": payload}

    def test_the_folds(self):
        import of_loops
        import of_studio_views as V
        self.assertEqual(tuple(of_loops.KINDS), V.LOOP_KINDS)
        pr = lambda i, ts, upd, state, org="acme": self.ev(i, "of.pr_state", ts, {
            "url": "https://github.com/acme/arb/pull/7", "updated_at": upd, "state": state}, org)
        ch = V.PR_STATES.fold({}, [pr(1, "2026-11-01T10:00:00Z", "2026-11-01T10:00:00Z", "open"),
                                   pr(2, "2026-11-02T10:00:00Z", "2026-11-02T09:00:00Z", "open"),
                                   pr(3, "2026-11-03T10:00:00Z", "2026-11-01T11:00:00Z", "open"),   # an older state, late
                                   pr(4, "2026-11-03T10:00:00Z", "2026-11-01T11:00:00Z", "open", org="beta")])
        self.assertEqual({k: v["event_id"] for k, v in ch.items()}, {"acme|arb#7": "x2", "beta|arb#7": "x4"})
        rows = dict(ch)
        self.assertEqual(V.PR_STATES.fold(rows, [pr(5, "2026-11-01T12:00:00Z", "2026-11-01T12:00:00Z", "closed")]), {})
        self.assertEqual(V.PR_STATES.fold(rows, [pr(6, "2026-11-05T12:00:00Z", "2026-11-05T12:00:00Z", "closed")])
                         ["acme|arb#7"]["payload"]["state"], "closed")
        d = V.DIFFS_APPLIED.fold({}, [self.ev(7, "of.diff_applied", "2026-11-06T08:00:00Z",
                                              {"id": "del-1", "kind": "delegate", "org": "acme", "diff": "x" * 1000})], )
        self.assertEqual(d["x7"]["payload"], {"id": "del-1", "kind": "delegate", "org": "acme"})   # not the diff's text
        self.assertEqual(of_model.delegation_effective(d.values()), {"del-1": of_model.epoch("2026-11-06T08:00:00Z")})
        lp = self.ev(8, "of.loop_run", "2026-11-07T08:00:00Z", {"work": "w", "value": 1.0})
        self.assertEqual(V.LOOP_EVENTS.fold({}, [lp])["x8"]["payload"], {"work": "w", "value": 1.0})

    def test_read_through_the_listeners_store(self):
        import tempfile
        from unittest import mock
        import of_fold
        import of_store
        import of_studio_views as V
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"OF_DB": os.path.join(d, "of.db")}):
            conn = of_store.connect()
            conn.execute("INSERT INTO event (rowid, event_id, ts, name, org, source, payload, record) VALUES (?,?,?,?,?,?,?,?)",
                         (10, "x9", "2026-11-07T08:00:00Z", "of.loop_run", "acme", "of", '{"work": "w"}', "{}"))
            conn.commit()
            self.assertIsNone(V.rows_of(V.LOOP_EVENTS))                        # never built: the caller reads as before
            p = of_fold.FoldProcessor(V.LOOP_EVENTS)
            p.handle(conn, [self.ev(1, "of.loop_run", "2026-11-07T07:00:00Z", {"work": "w"}),
                            self.ev(2, "of.loop_run", "2026-11-07T07:30:00Z", {"work": "w"}, org="beta")])
            conn.commit()
            conn.close()
            got = V.rows_of(V.LOOP_EVENTS, lambda x: x.get("org") == "acme")
            self.assertEqual([r["event_id"] for r in got], ["x1", "x9"])           # the view, and the log's tail after it
            with mock.patch.object(of_model, "load_events", side_effect=AssertionError("the view, not the log")):
                dd = types_ns(org="acme", _source=None, rows=[])
                self.assertEqual([r["event_id"] for r in of_studio.Data.loop_rows(dd)], ["x1", "x9"])
        dd = types_ns(org="acme", _source=None, rows=[], _org_cfg={"name": "acme", "paths": []}, _others=[])
        from unittest import mock
        loop = dict(ev(2, "2026-11-01T00:00Z", "of.loop_run", "s"), org="acme")
        dd.rows = [loop]
        with mock.patch("of_studio_views.rows_of", return_value=None), \
                mock.patch.object(of_model, "load_events", side_effect=AssertionError("never the log's whole history")):
            self.assertEqual(of_studio.Data.pr_state_rows(dd), [])               # no view built yet: the page's own rows
            self.assertEqual(of_studio.Data.loop_rows(dd), [loop])
            self.assertEqual(of_studio.Data.diff_rows(dd), [])


def types_ns(**kw):
    import types
    return types.SimpleNamespace(**kw)


class StructureInputTest(unittest.TestCase):
    """Who works with whom over a window, for a structure review (of_conductor msg 01a1d096-4ca3, 2026-11-12): messages
    once each, hand-overs and asks as pairs, rolled up to units with the line to one's owner apart; works that couple
    units; each position's load; positions finished or without work (`of model coupling`)."""
    A, B = "2026-11-04T00:00Z", "2026-11-05T00:00Z"
    DOC = {"organization": "acme",
           "systems": {"acme": {"keeper": "acme_org"}, "k8s": {"keeper": "k8s_keeper"}, "bot": {"keeper": "bot_operator"},
                       "bot.send": {"parent": "bot"}},
           "units": {"platform": {"owner": "plat_owner", "systems": ["k8s"]}, "trading": {"owner": "founder", "systems": ["bot"]}},
           "delegations": [{"id": "del-1", "unit": "platform", "systems": ["k8s"], "positions": ["k8s_keeper"],
                            "from_owner": "founder", "to_owner": "plat_owner"}],
           "positions": [{"name": "k8s_keeper", "system": "k8s", "holder": {"session": "s-k8s"}},
                         {"name": "plat_owner", "system": "acme", "holder": {"runtime": "human"}},
                         {"name": "bot_operator", "system": "bot", "holder": {"session": "s-op"}},
                         {"name": "bot_search", "system": "bot", "owner": "bot_operator", "holder": {"session": "s-search"}},
                         {"name": "acme_org", "system": "acme", "holder": {"session": "s-org"}},
                         {"name": "idle_pos", "system": "k8s"},
                         {"name": "old_pos", "system": "bot", "status": "finished"}]}

    def rows(self):
        out = lambda i, ts, sid, pl, src="of", pos=None: ev(i, ts, "of.agent_message_out", sid, pl, position=pos, source=src)
        inn = lambda i, ts, sid, pl, src="of", pos=None: ev(i, ts, "of.agent_message_in", sid, pl, position=pos, source=src)
        return [
            out(1, "2026-11-04T01:00:00Z", "s-search", {"to": "acme:k8s_keeper", "to_position": "k8s_keeper", "msg_id": "m1",
                                                        "delivery": "queued", "via": "relay"}, pos="bot_search"),
            inn(2, "2026-11-04T01:00:05Z", "s-k8s", {"from": "acme:bot_search", "msg_id": "m1", "delivery": "delivered"}),
            inn(3, "2026-11-04T02:00:00Z", "s-op", {"from": "acme:k8s_keeper", "msg_id": "m2", "delivery": "delivered"}),  # another machine
            out(4, "2026-11-04T03:00:00Z", "s-k8s", {"to": "other:k8s_keeper", "to_position": "k8s_keeper", "msg_id": "m3"}),
            out(5, "2026-11-04T04:00:00Z", "s-op", {"to": "k8s_keeper", "to_position": "k8s_keeper", "delivery": "delivered",
                                                    "text": "deploy please"}, src="hook"),
            out(6, "2026-11-04T05:00:00Z", "s-k8s", {"to": "uds:/tmp/x.sock", "to_position": None, "delivery": "delivered",
                                                     "text": "the node is back"}, src="hook"),
            inn(7, "2026-11-04T05:00:01Z", "s-op", {"from": "uds:/tmp/y.sock", "from_kind": "peer",
                                                    "text": '<cross-session-message from="uds:/tmp/y.sock">the node is back'}, src="hook"),
            out(8, "2026-11-04T06:00:00Z", "s-k8s", {"to": "acme:plat_owner", "to_position": "plat_owner", "msg_id": "m4"}),
            out(9, "2026-11-04T07:00:00Z", "s-op", {"to": "nobody", "delivery": "unresolved", "text": "hello"}, src="hook"),
            out(10, "2026-11-03T07:00:00Z", "s-op", {"to": "acme:k8s_keeper", "msg_id": "m0"}),            # before the window
            # sent before the window, delivered in it: the window it was sent in counts it (PR 96 review)
            out(15, "2026-11-03T23:59:58Z", "s-search", {"to": "acme:k8s_keeper", "msg_id": "m5"}, pos="bot_search"),
            inn(16, "2026-11-04T00:00:03Z", "s-k8s", {"from": "acme:bot_search", "msg_id": "m5", "delivery": "delivered"}),
            ev(11, "2026-11-04T08:00:00Z", "of.turn_end", "s-op"), ev(12, "2026-11-04T09:00:00Z", "of.turn_end", "s-op"),
            ev(13, "2026-11-04T08:00:00Z", "of.turn_end", "s-k8s"), ev(14, "2026-11-04T08:00:00Z", "of.turn_end", "s-search"),
        ]

    def inputs(self):
        hs = [{"from": "acme_org", "to": "acme:k8s_keeper", "proposed_at": "2026-11-04T10:00Z"},
              {"from": "bot_search", "to": "bot_operator", "proposed_at": "2026-11-03T10:00Z"}]           # before the window
        asks = [({"ts": "2026-11-04T11:00Z", "position": "k8s_keeper", "kind": "question (declared)"}, "plat_owner"),
                ({"ts": "2026-11-04T11:00Z", "position": "bot_operator", "kind": "question (declared) blocking"}, of_model.HUMAN),
                ({"ts": "2026-11-04T11:00Z", "position": "bot_search", "kind": "question (heuristic)"}, of_model.HUMAN)]
        works = [{"id": "w1", "state": "active", "doers": ["bot_operator", "k8s_keeper"], "systems": ["bot.send", "k8s"],
                  "waits": [{"position": "bot_operator", "on": "k8s_keeper"}]},
                 {"id": "w2", "state": "done", "doers": ["bot_search"], "systems": ["bot"]}]
        return works, hs, asks

    def test_messages_are_counted_once_each(self):
        m = of_model.build(self.DOC, [], at=self.B, org="acme")
        a, b = of_model.epoch(self.A), of_model.epoch(self.B)
        self.assertEqual(dict(of_model.peer_pairs(m, self.rows(), a, b)),
                         {("bot_search", "k8s_keeper"): 1, ("k8s_keeper", "bot_operator"): 2,
                          ("bot_operator", "k8s_keeper"): 1, ("k8s_keeper", "plat_owner"): 1})
        works, hs, asks = self.inputs()
        pairs = of_model.interactions(m, self.rows(), a, b, hs, asks)
        self.assertEqual(pairs[("acme_org", "k8s_keeper")], {"messages": 0, "handovers": 1, "asks": 0})
        self.assertEqual(pairs[("k8s_keeper", "plat_owner")], {"messages": 1, "handovers": 0, "asks": 1})
        self.assertNotIn(("bot_search", "bot_operator"), pairs)

    def test_units_load_and_works(self):
        m = of_model.build(self.DOC, [], at=self.B, org="acme")
        works, hs, asks = self.inputs()
        s = of_model.structure_input(m, self.rows(), of_model.epoch(self.A), of_model.epoch(self.B), works, hs, asks)
        self.assertEqual(s["units"], {"(no unit)": ["acme_org", "plat_owner"], "platform": ["idle_pos", "k8s_keeper"],
                                      "trading": ["bot_operator", "bot_search", "old_pos"]})
        self.assertTrue(s["pairs"][("k8s_keeper", "plat_owner")]["line"])      # its delegated unit's owner, in another unit
        self.assertFalse(s["pairs"][("bot_search", "k8s_keeper")]["line"])
        self.assertEqual(s["unit_dsm"][("platform", "(no unit)")], {"messages": 1, "handovers": 0, "asks": 1, "pairs": 1, "line": 2})
        k = s["positions"]["k8s_keeper"]
        self.assertEqual((k["turns"], k["messages_in"], k["senders"], k["units_in"], k["received_other_units"]),
                         (1, 2, ["acme_org", "bot_operator", "bot_search"], ["(no unit)", "trading"], 3))
        self.assertEqual((k["works_open"], k["works_active"], k["waited_on"]), (["w1"], ["w1"], ["w1"]))
        self.assertEqual((s["positions"]["bot_operator"]["asks_owner"], s["positions"]["bot_operator"]["asks_owner_declared"]), (1, 1))
        self.assertEqual((s["positions"]["bot_search"]["asks_owner"], s["positions"]["bot_search"]["asks_owner_declared"]), (1, 0))
        self.assertEqual(s["works_across_units"], {"by_doers": {("platform", "trading"): ["w1"]},
                                                   "by_systems": {("platform", "trading"): ["w1"]}})   # bot.send: bot's unit
        self.assertEqual((s["finished"], s["idle"], s["busy_without_work"]),
                         (["old_pos"], ["acme_org", "idle_pos", "plat_owner"], ["bot_search"]))
        # the command: text and JSON
        import contextlib
        import io
        import json
        import types
        from unittest import mock
        import of_studio_cli
        args = types.SimpleNamespace(json=False, days=1, top=5)
        for as_json in (False, True):
            args.json, buf = as_json, io.StringIO()
            with mock.patch.object(of_studio_cli, "coupling_input", return_value=({"name": "acme"}, s)), \
                    contextlib.redirect_stdout(buf):
                of_studio_cli.cmd_coupling(args)
            out = buf.getvalue()
            if as_json:
                j = json.loads(out)
                self.assertEqual(j["pairs"]["k8s_keeper>plat_owner"]["line"], True)
                self.assertEqual(j["works_across_units"]["by_doers"], {"platform>trading": ["w1"]})
            else:
                for want in ("messages 5 · hand-overs 1 · asks to a unit owner 1 · asks to the owner 2 (1 with of ask)",
                             "STRONGEST CROSS-UNIT PAIRS, PEERS", "MOST DEPENDED ON", "FINISHED (status not active): old_pos",
                             "ACTIVE, NO TURN AND NO OPEN WORK: acme_org, idle_pos, plat_owner"):
                    self.assertIn(want, out)


def correction(i, ts, sid=None, position=None, repeat_of=None, rule="say the money metric before a speed change", **pl):
    payload = dict({"position": position, "rule": rule, "kind": "process", "repeat_of": repeat_of}, **pl)
    return dict(ev(i, ts, "of.founder_correction", sid, {k: v for k, v in payload.items() if v is not None}), source="of")


class CorrectionTest(unittest.TestCase):
    """The repeat-correction rate per position and ISO week (RFC 0006 §2.4, step 5)."""
    B = "2026-11-05T00:00Z"   # a Thursday: its ISO week, 2026-W45, began on Monday 2026-11-02

    def rows(self):
        return [
            correction(1, "2026-09-01T10:00Z", position="bot_search"),                    # before the weeks shown
            correction(2, "2026-10-28T10:00Z", position="bot_search", prompt_id="p2"),    # W44
            correction(3, "2026-11-03T10:00Z", position="bot_search", repeat_of="e2", prompt_id="p3"),
            correction(4, "2026-11-03T10:05Z", position="bot_search", repeat_of="e2", prompt_id="p3"),  # the judge retried
            correction(5, "2026-11-04T09:00Z", position="bot_search", rule="other"),
            correction(6, "2026-11-04T11:00Z", sid="s-k8s"),                                # the session's position
            correction(7, "2026-11-05T00:00Z", position="bot_search", repeat_of="e2"),     # at b: not yet
        ]

    def test_rate_per_position_and_week(self):
        m = of_model.build(DOC, [], at=self.B)
        rc = M.repeat_corrections(m, self.rows(), self.B, weeks=2)
        self.assertEqual(rc["weeks"], ["2026-W44", "2026-W45"])
        self.assertEqual(rc["from"], "2026-10-26T00:00:00Z")
        self.assertTrue(rc["recorded"])
        bs = rc["positions"]["bot_search"]
        self.assertEqual(bs["weeks"]["2026-W44"], {"n": 1, "repeats": 0, "rate": 0.0})
        self.assertEqual(bs["weeks"]["2026-W45"], {"n": 2, "repeats": 1, "rate": 0.5})   # e4 is e3 again
        self.assertEqual((bs["n"], bs["repeats"], bs["rate"]), (3, 1, 0.333))
        self.assertEqual(bs["repeated_rules"], [("say the money metric before a speed change", 1)])
        self.assertEqual(rc["positions"]["k8s_keeper"]["weeks"]["2026-W45"]["n"], 1)
        self.assertEqual(rc["total"]["2026-W45"], {"n": 3, "repeats": 1, "rate": 0.333})

    def test_alias_counts_as_its_position(self):
        doc = dict(DOC, positions=[dict(p, aliases=["searcher"]) if p["name"] == "bot_search" else p
                                   for p in DOC["positions"]])
        m = of_model.build(doc, [], at=self.B)
        rc = M.repeat_corrections(m, [correction(1, "2026-11-03T10:00Z", position="searcher")], self.B)
        self.assertEqual(list(rc["positions"]), ["bot_search"])

    def test_owner_page_table_and_unit_view(self):
        d = StudioTest().data(self.rows())
        html = of_studio.render("owner", d)
        self.assertIn("Repeat corrections", html)
        self.assertIn('<td title="1 of 2">50.0% <span class="src">1/2</span></td>', html)
        self.assertIn("say the money metric before a speed change ×1", html)
        unit = of_studio.render("owner", StudioTest().data(self.rows(), unit="colleague"))
        self.assertIn("k8s_keeper", unit.split("Repeat corrections")[1])
        self.assertNotIn("bot_search", unit.split("Repeat corrections")[1])

    def test_cli_table(self):
        import contextlib
        import io
        from unittest import mock
        import of_studio_cli
        m = of_model.build(DOC, [], at=self.B, org="acme")
        out = io.StringIO()
        with mock.patch.object(of_studio_cli, "_model", lambda args, rows: ({"name": "acme"}, m, self.rows())), \
                contextlib.redirect_stdout(out):
            of_studio_cli.main(["model", "corrections", "--weeks", "2"])
        text = out.getvalue()
        self.assertIn("acme: repeat corrections (rc-v0), 2026-10-26", text)
        self.assertRegex(text, r"bot_search\s+0% 0/1\s+50% 1/2\s+33% 1/3")
        self.assertRegex(text, r"all\s+0% 0/1\s+33% 1/3\s+25% 1/4")

    def test_owner_page_before_the_judge_writes(self):
        html = of_studio.render("owner", StudioTest().data())
        self.assertIn("Not recorded yet", html)


class JudgedAskTest(unittest.TestCase):
    def test_the_judges_no_is_not_an_ask(self):
        rows = [question(1, "2026-11-04T10:00Z", "s-search"),
                {"event_id": "j1", "ts": "2026-11-04T10:00:20Z", "name": "of.agent_question_judged", "session_id": "s-search",
                 "position": None, "cwd": "~/acme", "source": "of", "payload": {"ask_id": "e1", "verdict": "not_a_question"}},
                question(2, "2026-11-04T12:00Z", "s-op")]   # not judged yet: counted, as before the judge
        m = of_model.build(DOC, [], at=MeasuresTest.B)
        self.assertEqual([k["event_id"] for k in M.asks_of(m, rows)], ["e2"])
        self.assertEqual(M.owner(m, rows, MeasuresTest.A, MeasuresTest.B)["arrivals"], 1)


if __name__ == "__main__":
    unittest.main()


class SystemsEvidenceTest(unittest.TestCase):
    """RFC 0007 step 4: each system's evidence, the cells view, and the code activity as model output."""
    B = "2026-11-05T00:00Z"

    def doc(self):
        own = {"bot_operator": [{"system": "bot", "method": "build", "decides": True},
                                {"system": "bot", "method": "operate", "decides": True}],
               "bot_search": [{"system": "bot", "method": "build"}, {"system": "bot", "method": "verify"},
                              {"system": "bot", "method": "pricing"}, {"system": "nosuch", "method": "build"}],
               "k8s_keeper": [{"system": "bot", "method": "build"}, {"system": "k8s", "method": "operate", "decides": True},
                              {"system": "k8s", "method": "cook"}],
               "colleague": [{"system": "k8s", "method": "operate", "decides": True}],
               "data_keeper": [{"system": "data", "method": "data", "decides": True}]}
        systems = dict(DOC["systems"])
        systems["bot"] = dict(systems["bot"], needs=["build", "verify", "operate", "researching"],
                              runs={"where": "k8s shop/bot", "evidence": "infra:values.yaml"},
                              money="P&L line: storefront sales revenue", confirmed={"keeper": "abcd1234"})
        systems["k8s"] = dict(systems["k8s"], needs=["operate"], confirmed={"keeper": "zzzz9999"}, runs="nowhere")
        systems["data"] = dict(systems["data"], needs=["data"], governed_by="external:dana")
        systems["old"] = {"kind": "target", "lifecycle": "retired", "needs": ["build"]}
        return dict(DOC, methods={"pricing": "prices and bids"}, systems=systems,
                    positions=[dict(p, owns=own.get(p["name"], [])) for p in DOC["positions"]])

    def rows(self):
        def wr(i, ts, num, repo, paths=None, sid=None, author="vp", **kw):
            pl = {"source": "gh", "repo": f"o/{repo}", "number": num, "author": author, "merged_at": ts, "title": "t"}
            if paths is not None:
                pl["paths"] = paths
            pl.update(kw)
            return ev(i, ts, "of.work_record", sid, pl)

        def prs(i, ts, num, state, **kw):
            return ev(i, ts, "of.pr_state", None, dict({"repo": "o/arb", "number": num, "state": state, "author": "vp"}, **kw))
        return [
            wr(1, "2026-11-01T10:00Z", 1, "arb", ["crates/bot/src/a.rs", "crates/bot/src/b.rs"], sid="s-op"),
            wr(2, "2026-11-02T10:00Z", 2, "infra", ["k8s/x.yaml"], author="dana",
               touched=[{"repo": "arb", "path": "crates/bot/c.rs"}]),
            wr(3, "2026-11-02T11:00Z", 3, "arb", ["crates/bot/d.rs"], author="dependabot[bot]"),
            ev(4, "2026-11-03T09:00Z", "of.work_record", "s-search", {"source": "pr-link", "url": "https://github.com/o/arb/pull/4"}),
            wr(5, "2026-11-03T10:00Z", 4, "arb", ["crates/bot/z.rs"]),
            wr(6, "2026-09-01T10:00Z", 6, "arb", ["crates/bot/old.rs"], sid="s-op"),    # before the 30 days
            prs(7, "2026-11-03T10:00Z", 7, "open", systems=["bot"]),
            prs(8, "2026-11-04T10:00Z", 7, "closed", systems=["bot"]),                    # closed since: not open
            prs(9, "2026-11-04T10:00Z", 9, "open", paths=["crates/bot/q.rs"]),
            wr(10, "2026-11-04T12:00Z", 10, "arb", ["docs/readme.md"]),                     # no system claims it
        ]

    def model(self):
        return of_model.build(self.doc(), [], at=self.B, org="acme")

    def test_registry_fields(self):
        m = self.model()
        self.assertEqual(m["systems"]["bot"]["runs"], {"where": "k8s shop/bot", "evidence": "infra:values.yaml"})
        self.assertEqual(m["systems"]["k8s"]["runs"], {"where": "nowhere", "evidence": None})
        self.assertEqual(m["systems"]["bot"]["confirmed"], {"keeper": "abcd1234"})
        self.assertEqual(m["positions"]["bot_operator"]["owns"][0], {"system": "bot", "method": "build", "decides": True})
        import json
        self.assertNotIn("paths", json.loads(of_model.snapshot(m))["systems"]["bot"])   # no paths in snapshots

    def test_cells_gaps_overlaps_and_unknown(self):
        c = self.model()["cells"]
        self.assertIn("pricing", c["methods"])
        gaps = {(r["system"], r["method"]): r["gap"] for r in c["gaps"]}
        self.assertEqual(gaps, {("bot", "verify"): "no_decider", ("data", "data"): "nobody"})   # not old/build: retired
        data = next(r for r in c["cells"] if (r["system"], r["method"]) == ("data", "data"))
        self.assertEqual(data["inactive"], ["data_keeper"])                     # a parked decider owns nothing
        self.assertEqual([(r["system"], r["method"], r["doers"]) for r in c["overlaps"]],
                         [("bot", "build", ["bot_operator", "bot_search", "k8s_keeper"])])
        self.assertEqual([r["deciders"] for r in c["two_deciders"]], [["colleague", "k8s_keeper"]])
        pricing = next(r for r in c["cells"] if r["method"] == "pricing")
        self.assertEqual((pricing["needed"], pricing["gap"]), (False, None))    # held, not needed: never a gap
        self.assertEqual(sorted((u["position"] or "", u["why"]) for u in c["unknown"]),
                         [("", "unknown kind of work in needs"), ("bot_search", "unknown system"),
                          ("k8s_keeper", "unknown kind of work")])

    def test_governance_facts_and_ask_ids(self):
        ev_ = of_model.evidence(self.model(), None, {"abcd1234-0000-7000-8000-000000000001"})
        state = lambda sid: {f["fact"]: f["state"] for f in ev_[sid]["governance"]}
        self.assertEqual(state("bot"), {"keeper": "confirmed"})
        self.assertEqual(state("k8s"), {"keeper": "ask_not_found"})
        self.assertEqual(state("data"), {"keeper": "unconfirmed", "governed_by": "unconfirmed"})
        self.assertEqual(state("old"), {"lifecycle": "unconfirmed"})
        self.assertEqual(state("trading"), {})
        self.assertEqual((ev_["k8s"]["unconfirmed"], ev_["bot"]["unconfirmed"]), (1, 0))
        self.assertEqual(of_model.evidence(self.model())["k8s"]["governance"][0]["state"], "confirmed")   # not checked

    def test_code_activity(self):
        b = of_model.epoch(self.B)
        act = of_model.code_activity(self.model(), self.rows(), b - 30 * 86400, b, areas_depth=2)
        bot, k8s = act["systems"]["bot"], act["systems"]["k8s"]
        self.assertEqual((act["records"], act["unmapped"], act["bots"]), (4, 1, 1))
        self.assertEqual((bot["merged"], bot["open"], bot["unattributed"]), (3, 1, 1))
        self.assertEqual(bot["writers"], {"bot_operator": 1, "bot_search": 1})    # bot_search by its pr-link
        self.assertEqual((k8s["merged"], k8s["authors"]), (1, {"dana": 1}))
        self.assertEqual(bot["last"], "2026-11-03T10:00:00Z")
        self.assertEqual(act["co_change"], [{"a": "bot", "b": "k8s", "prs": 1, "weighted": 1.0, "wide": 0}])
        self.assertEqual(act["areas"]["arb/crates/bot"]["records"], 3)
        self.assertEqual((act["areas"]["arb/crates/bot"]["system"], act["areas"]["infra/k8s"]["system"],
                          act["areas"]["arb/docs"]["system"]), ("bot", "k8s", None))
        self.assertEqual([(p["a"], p["b"], p["prs"]) for p in act["area_co_change"]], [("arb/crates/bot", "infra/k8s", 1)])

    def data(self, unit=None):
        d = of_studio.Data.__new__(of_studio.Data)
        d.orgs, d.org, d.now = ["acme"], "acme", of_model.epoch(self.B)
        d.a, d.b = d.now - 7 * 86400, d.now
        d.rows, d.unit = self.rows(), unit
        d.compute(of_model.build(self.doc(), d.rows, at=d.now, org="acme", rev="undated:x", window_h=168), unit)
        return d

    def test_systems_page(self):
        d = self.data()
        html = of_studio.render("systems", d)
        self.assertIn('<a class="tab on" href="/studio/systems?org=acme">Systems</a>', html)
        self.assertIn("k8s shop/bot", html)
        self.assertIn("P&amp;L line: storefront sales revenue", html)
        self.assertIn("3 merged · 1 open", html)
        self.assertIn("bot_operator 1, bot_search 1", html)
        self.assertIn('title="dana 1">1 by no position', html)
        self.assertIn("<b>keeper</b> bot_operator <span class=\"src\">✓ ask abcd1234</span>", html)  # not checked here
        self.assertIn("<b>governed_by</b> external:dana <span class=\"flag\"", html)
        self.assertIn("ask ids not checked against the store here", html)
        self.assertIs(d.code_activity(), d.code_activity())   # computed once per page
        d.full["systems"]["k8s"]["paths"] = ["arb/crates/bot/**"]   # k8s_keeper's unit, written by the founder's positions
        d.full["systems"]["bot"]["paths"] = ["arb/none/**"]
        unit = self.data(unit="colleague")
        unit.full = d.full
        unit.__dict__.pop("_code_activity", None)
        html = of_studio.render("systems", unit)
        self.assertIn("outside the unit 2", html)
        self.assertNotIn("bot_operator", html)

    def test_cells_page_and_unit_view(self):
        html = of_studio.render("cells", self.data())
        self.assertIn('title="bot · verify: needed · no decider · doers: bot_search">1</td>', html)
        self.assertIn('<td class="cell w" title="bot · build', html)
        self.assertIn("doers, no decider", html)
        self.assertIn("Two deciders on one cell", html)
        unit = of_studio.render("cells", self.data(unit="colleague"))
        self.assertIn("k8s_keeper, +2 outside the unit", unit)      # bot · build: its own doer, the others counted
        self.assertNotIn("bot_search", unit)
        self.assertNotIn("bot_operator", unit)
        empty = StudioTest().data()
        self.assertIn("No system lists <code>needs:</code>", of_studio.render("cells", empty))

    def test_cli_cells_and_evidence(self):
        import contextlib
        import io
        from unittest import mock
        import of_studio_cli
        m = self.model()
        with mock.patch.object(of_studio_cli, "_model", return_value=({"name": "acme"}, m, self.rows())), \
                mock.patch.object(of_studio_cli, "_code_rows", return_value=[]), \
                mock.patch.object(of_studio_cli, "_ask_ids", return_value=None):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                of_studio_cli.main(["model", "cells", "--org", "acme"])
                of_studio_cli.main(["model", "evidence", "--org", "acme", "--json"])
                of_studio_cli.main(["model", "activity", "--org", "acme", "--json", "--areas", "2"])
        text = out.getvalue()
        self.assertIn("needed, no owner: 2", text)
        self.assertIn("bot     verify  no_decider", text)
        self.assertIn("unknown system", text)
        self.assertIn('"where": "k8s shop/bot"', text)
        self.assertIn('"area_co_change"', text)


class KeeperHistoryTest(unittest.TestCase):
    """keeper_since reads the registry's history once: each revision's keepers persist on disk by commit id."""

    def test_keeper_since_and_disk_cache(self):
        import subprocess
        import tempfile
        from unittest import mock
        repo = tempfile.mkdtemp()
        git = lambda *a, **kw: subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-C", repo, *a],
                                              check=True, capture_output=True, env=dict(os.environ, **kw))
        git("init", "-q")
        os.makedirs(os.path.join(repo, "registry"))
        for i, (keeper, broken) in enumerate([("a", False), ("b", False), ("b", True), ("b", False)]):
            with open(os.path.join(repo, "registry", "positions.yaml"), "w") as fh:
                fh.write(f"organization: x\nsystems:\n  s1:\n    keeper: {keeper}\n\n  s2: {{keeper: z}}\n"
                         f"positions:\n  - name: {keeper}\n" + ("    bad: [unclosed\n" if broken else ""))
            when = f"2026-11-0{i + 1}T00:00:00Z"
            git("add", "-A")
            git("commit", "-q", "-m", f"r{i}", GIT_AUTHOR_DATE=when, GIT_COMMITTER_DATE=when,
                GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@x", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@x")
        of_model._registry_history.cache_clear()
        self.assertEqual(of_model.keeper_since(repo, "s1", "b"), of_model.epoch("2026-11-02T00:00Z"))
        self.assertEqual(of_model.keeper_since(repo, "s2", "z"), of_model.epoch("2026-11-01T00:00Z"))
        self.assertIsNone(of_model.keeper_since(repo, "s1", "a"))         # not its keeper now
        self.assertTrue(os.path.exists(of_model._keepers_cache_path(repo, "registry/positions.yaml")))
        of_model._registry_history.cache_clear()                          # a new process: nothing parsed again
        with mock.patch.object(of_model, "_keepers_of", side_effect=AssertionError("parsed again")):
            self.assertEqual(of_model.keeper_since(repo, "s1", "b"), of_model.epoch("2026-11-02T00:00Z"))


class CheckoutReadTest(unittest.TestCase):
    """Studio, the model and `of works` read a checkout as bin/of_protected.py runs git: a configuration a session
    wrote, naming a signature program or a promisor remote, runs no program (of_review's probes on organic-framework
    PR 507; of_server, msg 01a202e4-7043). Each case first shows that plain git runs the program on that checkout."""

    def setUp(self):
        import shutil
        import tempfile
        if not os.path.isfile("/usr/bin/git"):
            self.skipTest("no system git")
        self.top = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.top, True)
        self.mark = os.path.join(self.top, "ran")
        self.prog = os.path.join(self.top, "marker.sh")
        with open(self.prog, "w") as fh:
            fh.write(f"#!/bin/sh\n: > '{self.mark}'\nexit 1\n")
        os.chmod(self.prog, 0o700)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_") and k != "SSH_AUTH_SOCK"}
        self.env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0",
                        GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")

    def git(self, repo, *args, stdin=None, check=True):
        import subprocess
        return subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-C", repo, *args],
                              input=stdin, capture_output=True, text=True, check=check, env=self.env).stdout.strip()

    def repo(self, name):
        """A checkout whose default branch is origin/main: one signed commit with a registry and an RFC."""
        r = os.path.join(self.top, name)
        os.makedirs(os.path.join(r, "registry"))
        os.makedirs(os.path.join(r, "docs", "rfc"))
        with open(os.path.join(r, of_studio.REGISTRY_FILE), "w") as fh:
            fh.write("systems:\n  s1: {keeper: a}\npositions: []\n")
        with open(os.path.join(r, "docs", "rfc", "0001-x.md"), "w") as fh:
            fh.write("# X\n")
        self.git(r, "init", "-q", "-b", "main")
        self.git(r, "add", "-A")
        self.git(r, "commit", "-q", "-m", "one")
        head, _, msg = self.git(r, "cat-file", "commit", "HEAD").partition("\n\n")
        signed = head + "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n aGk=\n -----END PGP SIGNATURE-----\n\n" + msg + "\n"
        sha = self.git(r, "hash-object", "-t", "commit", "-w", "--stdin", stdin=signed)
        self.git(r, "update-ref", "refs/heads/main", sha)
        self.git(r, "update-ref", "refs/remotes/origin/main", sha)
        self.git(r, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
        return r

    def signature(self, name):
        r = self.repo(name)
        with open(os.path.join(r, ".git", "config"), "a") as fh:
            fh.write(f"[log]\n\tshowSignature = true\n[gpg]\n\tprogram = {self.prog}\n")
        return r

    def promisor(self, name):
        """A partial clone that lacks its commit's tree, with a promisor remote whose upload-pack is the marker."""
        r = self.repo(name)
        tree = self.git(r, "rev-parse", "HEAD^{tree}")
        path = os.path.join(r, ".git", "config")
        with open(path) as fh:
            cfg = fh.read().replace("repositoryformatversion = 0", "repositoryformatversion = 1")
        with open(path, "w") as fh:
            fh.write(cfg + f'[extensions]\n\tpartialClone = p\n[remote "p"]\n\turl = .\n\tpromisor = true\n'
                           f'\tuploadpack = {self.prog}\n')
        obj = os.path.join(r, ".git", "objects", tree[:2], tree[2:])
        os.chmod(obj, 0o600)
        os.remove(obj)
        return r

    def reads(self, r):
        """Every git read of a checkout in of_works, of_model and of_studio, as each is called."""
        import of_works
        orgs_file = os.path.join(self.top, "orgs.yaml")
        with open(orgs_file, "w") as fh:
            fh.write(f"orgs:\n  - name: acme\n    path: {r}\n    paths: [{r}]\n")
        of_model._registry_history.cache_clear()
        return {"works log": of_works._mainline(r, object()),
                "works rfc log": of_works._doc_commits(r, object()),
                "works branches": of_works._branches(r, object()),
                "works files": of_works._cat_files(r, ["origin/HEAD:registry/positions.yaml"]),
                "registry at": of_model.registry_at(r, at=time.time() + 5)[1],
                "keeper since": of_model.keeper_since(r, "s1", "a"),
                "registry moved": of_studio.registry_moved_since(0, orgs_file)}

    def ran(self):
        try:
            os.remove(self.mark)
            return True
        except FileNotFoundError:
            return False

    def test_a_signature_program_never_runs(self):
        r = self.signature("sig")
        self.git(r, "log", "-1", "origin/HEAD", check=False)
        self.assertTrue(self.ran(), "plain git log ran no signature program: the case shows nothing")
        got = self.reads(r)
        self.assertFalse(self.ran())
        self.assertEqual(len(got["works log"]), 1)                   # the reads still answer
        self.assertEqual(got["works log"][0][1], ["docs/rfc/0001-x.md", of_studio.REGISTRY_FILE])
        self.assertEqual(list(got["works rfc log"]), ["docs/rfc/0001-x.md"])
        self.assertEqual(list(got["works branches"]), ["main"])
        self.assertIn("s1", got["works files"]["origin/HEAD:registry/positions.yaml"])
        self.assertRegex(got["registry at"], r"^[0-9a-f]{40}$")
        self.assertIsNotNone(got["keeper since"])
        self.assertEqual(got["registry moved"], ["acme"])

    def test_a_promisor_remote_never_runs(self):
        r = self.promisor("lazy")
        self.git(r, "log", "-1", "--name-only", "origin/HEAD", check=False)
        if not self.ran():
            self.skipTest("this git runs no promisor remote for a missing tree")
        self.reads(self.promisor("lazy2"))
        self.assertFalse(self.ran())

    def test_a_repositorys_own_protocol_setting_runs_no_promisor_either(self):
        """A git that does not know GIT_NO_LAZY_FETCH (stood in for by taking it out) still fetches nothing, though
        the repository allows its own protocol over protocol.allow=never (of_review on organic-framework PR 510)."""
        import subprocess
        import of_protected
        from unittest import mock
        r = self.promisor("own")
        with open(os.path.join(r, ".git", "config"), "a") as fh:
            fh.write('[protocol "file"]\n\tallow = always\n')
        env = {k: v for k, v in of_protected._env().items() if k not in ("GIT_NO_LAZY_FETCH", "GIT_ALLOW_PROTOCOL")}
        subprocess.run(of_protected._git_cmd(r) + ["log", "-1", "--name-only", "origin/HEAD"], capture_output=True,
                       env=env, timeout=20)
        if not self.ran():
            self.skipTest("this git runs no promisor remote for a missing tree")
        real = of_protected._env
        with mock.patch.object(of_protected, "_env", lambda: {k: v for k, v in real().items()
                                                              if k != "GIT_NO_LAZY_FETCH"}):
            self.reads(r)
        self.assertFalse(self.ran())

    def test_a_blobless_clone_answers_unknown_never_wrong(self):
        """A partial clone lacks old blobs, and git_read fetches nothing: a read git cannot make is no answer, and
        nothing of it is kept on disk (of_review on organic-framework PR 510)."""
        import of_works
        up = os.path.join(self.top, "up")
        os.makedirs(os.path.join(up, "registry"))
        self.git(up, "init", "-q", "-b", "main")
        now = int(time.time())
        t = [now - 3 * 86400, now - 2 * 86400, now - 86400]
        body = "".join(f"line {i}\n" for i in range(200))
        for i in range(3):
            with open(os.path.join(up, of_studio.REGISTRY_FILE), "w") as fh:
                fh.write("systems:\n  web: {keeper: web_ops}\npositions:\n"
                         + "".join(f"  - {{name: web_p{n}}}\n" for n in range(i + 1)))
            if i == 0:
                with open(os.path.join(up, "a.txt"), "w") as fh:
                    fh.write(body)
            if i == 1:                                           # a rename: finding it reads both blobs
                self.git(up, "mv", "a.txt", "b.txt")
                with open(os.path.join(up, "b.txt"), "w") as fh:
                    fh.write(body.replace("line 7\n", "line seven\n"))
            self.git(up, "add", "-A")
            self.env.update(GIT_AUTHOR_DATE=f"{t[i]} +0000", GIT_COMMITTER_DATE=f"{t[i]} +0000")
            self.git(up, "commit", "-q", "-m", f"c{i}")
        self.git(up, "config", "uploadpack.allowFilter", "true")
        part = os.path.join(self.top, "part")
        self.git(self.top, "clone", "-q", "--filter=blob:none", f"file://{up}", part)
        revs = self.git(part, "rev-list", "--reverse", "HEAD").split()

        def answers():
            of_model._registry_history.cache_clear()
            doc, rev = of_model.registry_at(part, t[0] + 3600)
            return (len(doc.get("positions") or []), rev, of_model.keeper_since(part, "web", "web_ops"),
                    len(of_works._mainline(part, object())))

        n, rev, since, mainline = answers()
        self.assertEqual((n, rev[:8]), (3, "undated:"))          # the working file, marked so, not commit 0 as empty
        self.assertIsNone(since)                                   # unknown, not commit 2
        self.assertEqual(mainline, 3)
        for r in revs:                                             # the objects arrive
            self.git(part, "cat-file", "blob", f"{r}:{of_studio.REGISTRY_FILE}")
        self.assertEqual(answers(), (1, revs[0], float(t[0]), 3))

    def test_it_runs_the_system_git_without_the_users_configuration(self):
        import of_protected
        from unittest import mock
        with mock.patch.object(of_model.subprocess, "run") as run:
            of_model.git_read("/r", "log", "--no-show-signature", text=True)
        cmd, kw = run.call_args[0][0], run.call_args[1]
        self.assertEqual(cmd, of_protected._git_cmd("/r") + ["log", "--no-show-signature"])
        self.assertEqual(kw["env"], of_protected._env())
        self.assertIn("protocol.allow=never", cmd)
        self.assertEqual(kw["env"]["GIT_NO_LAZY_FETCH"], "1")
        with mock.patch.object(of_protected, "SYSTEM_GIT", "/nonexistent/git"), self.assertRaises(OSError):
            of_model.git_read("/r", "rev-parse", "HEAD")


class UnitUsageTest(unittest.TestCase):
    """The delegated units' usage refresh reads transcripts forward from saved offsets, inside a time budget."""

    def setUp(self):
        import tempfile
        self.dirs = [tempfile.mkdtemp(), tempfile.mkdtemp()]
        for p in (of_studio._usage_index_path(), of_studio._usage_cache_path()):
            if os.path.exists(p):
                os.remove(p)

    def index(self):
        import json
        with open(of_studio._usage_index_path()) as fh:
            return json.load(fh)

    def line(self, mid, ts, inp=10, out=5, w1=20, model=None):
        import json
        return json.dumps({"timestamp": ts, "message": {"id": mid, **({"model": model} if model else {}), "usage": {
            "input_tokens": inp, "output_tokens": out, "cache_read_input_tokens": 100,
            "cache_creation": {"ephemeral_1h_input_tokens": w1, "ephemeral_5m_input_tokens": 0}}}}) + "\n"

    def write(self, d, rel, text, mode="a"):
        path = os.path.join(d, "projects", "p", rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, mode) as fh:
            fh.write(text)
        return path

    def test_incremental_equals_full_read(self):
        from unittest import mock
        import of_capacity
        a, b = self.dirs
        main = self.write(a, "s1.jsonl", self.line("m1", "2026-11-03T10:00:00Z") * 2 + self.line("m0", "2026-10-30T10:00:00Z")
                          + '{"type": "user"}\n' + self.line("m2", "2026-11-03T11:00:00Z", inp=7))
        self.write(a, "s1/subagents/agent-x.jsonl", self.line("m3", "2026-11-03T12:00:00Z", out=50))
        self.write(b, "s1.jsonl", self.line("m1", "2026-11-03T10:00:00Z") + self.line("m2", "2026-11-03T11:00:00Z", inp=7))  # a move's copy
        self.write(a, "s9.jsonl", self.line("m9", "2026-11-03T10:00:00Z"))             # not a unit's session
        start = of_model.epoch("2026-11-01T00:00Z")
        with mock.patch.object(of_capacity, "config_dirs", return_value=[a, b]):
            self.assertTrue(of_studio._usage_advance("2026-11", start, {"s1"}, time.time() + 30))
            full = of_capacity.usage(dirs=[a, b], since=start, sessions={"s1"})["s1"]
            got = self.index()
            self.assertEqual(got["sessions"]["s1"]["fresh"], full["fresh"])           # m1 once, m2, m3; not m0, not m9
            self.assertAlmostEqual(got["sessions"]["s1"]["cost_usd"], full["cost_usd"])
            self.assertEqual(sorted(got["ids"]), ["m1", "m2", "m3"])
            self.write(a, "s1.jsonl", self.line("m4", "2026-11-04T10:00:00Z", inp=1000) + '{"partial": ')   # one more, one half-written
            with mock.patch.object(of_capacity, "usage_cost", wraps=of_capacity.usage_cost) as cost:
                self.assertTrue(of_studio._usage_advance("2026-11", start, {"s1"}, time.time() + 30))
                self.assertEqual(cost.call_count, 1)                                   # only m4 is read
            got2 = self.index()
            self.assertEqual(got2["sessions"]["s1"]["fresh"], full["fresh"] + 1000 + 5 + 20)
            self.assertEqual(got2["files"][main]["offset"], os.path.getsize(main) - len('{"partial": '))

    def test_deadline_keeps_progress_and_old_numbers(self):
        from unittest import mock
        import of_capacity
        a = self.dirs[0]
        self.write(a, "s1.jsonl", self.line("m1", "2026-11-03T10:00:00Z"))
        self.write(a, "s2.jsonl", self.line("m2", "2026-11-03T10:00:00Z"))
        model = {"org_units": {"u1": {"delegation": {"id": "d1"}}}}
        now = of_model.epoch("2026-11-05T00:00Z")
        with mock.patch.object(of_capacity, "config_dirs", return_value=[a]), \
                mock.patch.object(of_model, "session_positions", return_value={"s1": "p1", "s2": "p1"}), \
                mock.patch.object(of_diagnose, "unit_members", return_value=(set(), {"p1"})):
            self.assertEqual(of_studio.unit_usage(model, [], now, refresh=True, budget_s=-1), {})   # out of time: no numbers yet
            self.assertEqual(len(self.index()["files"]), 1)   # one file read before the deadline
            got = of_studio.unit_usage(model, [], now, refresh=True, budget_s=30)
        self.assertEqual((got["u1"]["sessions"], got["u1"]["fresh"]), (2, 70))


    def test_usage_per_position_day_and_model(self):
        """`of model usage` (a user organization's structure keeper, 2026-11-11): a unit's month per position, per UTC day and per model, the same
        count as the unit's budget row; an index of the old shape is read again; a partial index prints a gap."""
        import contextlib
        import io
        import json
        from unittest import mock
        import of_capacity
        import of_studio_cli
        a = self.dirs[0]
        self.write(a, "s1.jsonl", self.line("m1", "2026-11-03T10:00:00Z", model="claude-opus-5-5")
                   + self.line("m2", "2026-11-04T23:59:00Z", inp=100, model="claude-haiku-5-5"))
        self.write(a, "s2.jsonl", self.line("m3", "2026-11-04T01:00:00Z", out=500, model="claude-opus-5-5"))
        self.write(a, "s3.jsonl", self.line("m4", "2026-11-04T01:00:00Z"))                 # p3: another unit
        os.makedirs(os.path.dirname(of_studio._usage_index_path()), exist_ok=True)
        with open(of_studio._usage_index_path(), "w") as fh:                                 # the old shape, read to the end
            json.dump({"month": "2026-11", "files": {os.path.join(a, "projects", "p", f"s{i}.jsonl"): {"offset": 10 ** 6}
                                                     for i in (1, 2, 3)}, "ids": [], "sessions": {"s1": {"fresh": 1}}}, fh)
        model = {"org_units": {"u1": {"delegation": {"id": "d1", "to_owner": "boss",
                                                     "envelope": {"budget": {"tokens_month": 1000, "usd_month": 2}}}},
                               "u2": {"delegation": {"id": "d2"}}}}
        now = of_model.epoch("2026-11-05T00:00Z")
        members = {"u1": (set(), {"p1", "p2"}), "u2": (set(), {"p3", "p2"})}                   # p2 in both units
        with mock.patch.object(of_capacity, "config_dirs", return_value=[a]), \
                mock.patch.object(of_model, "session_positions", return_value={"s1": "p1", "s2": "p2", "s3": "p3"}), \
                mock.patch.object(of_diagnose, "unit_members", side_effect=lambda m, uid: members[uid]):
            self.assertFalse(of_studio.usage_by_position(model, [], now)["complete"])          # old shape: not read yet
            u = of_studio.usage_by_position(model, [], now, units=["u1"], refresh=True, budget_s=30)
            self.assertTrue(u["complete"])
            self.assertEqual(list(u["units"]), ["u1"])
            r = u["units"]["u1"]
            self.assertEqual((r["owner"], r["sessions"], r["budget_tokens"], r["budget_usd"]), ("boss", 2, 1000, 2))
            p1, p2 = r["positions"]["p1"], r["positions"]["p2"]
            self.assertEqual(p1["fresh"], 35 + 125)                                            # m1 and m2, re-read from 0
            self.assertEqual({d: v["fresh"] for d, v in p1["days"].items()}, {"2026-11-03": 35, "2026-11-04": 125})
            self.assertEqual(p1["models"], {"claude-opus-5-5": 35, "claude-haiku-5-5": 125})
            self.assertEqual((p2["fresh"], p2["also_in"], p1["also_in"]), (530, ["u2"], []))
            self.assertEqual(r["fresh"], 35 + 125 + 530)
            budget = of_studio.unit_usage(model, [], now, refresh=True, budget_s=30)            # the budget row's count
            self.assertEqual(budget["u1"]["fresh"], r["fresh"])
            self.assertAlmostEqual(budget["u1"]["cost_usd"], r["cost_usd"], places=2)
            out = io.StringIO()
            with mock.patch.object(of_studio_cli, "_model", return_value=({"name": "acme"}, model, [])), \
                    mock.patch.object(of_studio_cli, "_rows", return_value=[]), \
                    mock.patch.object(of_studio.time, "time", return_value=now), contextlib.redirect_stdout(out):
                of_studio_cli.main(["model", "usage", "--unit", "u1"])
            text = out.getvalue()
            self.assertIn("u1 (owner boss): 690 tokens of 1,000 (69.0%)", text)
            self.assertRegex(text, r"p2\* +1 +530 +76.8%")
            self.assertIn("* also in p2: u2 (counted in each unit)", text)                    # --unit u1 still says it
            self.assertIn("haiku-5-5 78.1%, opus-5-5 21.9%", text)                           # p1: 125 and 35 of 160
            self.assertRegex(text, r"11-04 +655 +[0-9.]+ +p2")                                # the unit's day, its top position
            out = io.StringIO()
            with mock.patch.object(of_studio_cli, "_model", return_value=({"name": "acme"}, model, [])), \
                    mock.patch.object(of_studio_cli, "_rows", return_value=[]), \
                    mock.patch.object(of_studio.time, "time", return_value=now), contextlib.redirect_stdout(out):
                of_studio_cli.main(["model", "usage", "--per-day"])
            self.assertRegex(out.getvalue(), r"11-04 +p1 +125 ")
            self.assertRegex(out.getvalue(), r"11-04 +p3 +35 ")                               # u2's position, its own table
            idx = self.index()
            idx["complete"] = False
            with open(of_studio._usage_index_path(), "w") as fh:
                json.dump(idx, fh)
            out = io.StringIO()
            with mock.patch.object(of_studio_cli, "_model", return_value=({"name": "acme"}, model, [])), \
                    mock.patch.object(of_studio_cli, "_rows", return_value=[]), \
                    mock.patch.object(of_studio.time, "time", return_value=now), contextlib.redirect_stdout(out):
                of_studio_cli.main(["model", "usage"])
            self.assertTrue(out.getvalue().startswith("gap: the usage index for 2026-11 has not read every transcript"))
            self.assertNotIn("tokens of", out.getvalue())


class IssuesAcrossOrgsTest(unittest.TestCase):
    """`of issues` lists and labels every organization's issues (of_architect, 2026-11-11: an OF team issue from the
    keeper digest answered "no single open issue matches")."""

    def issue(self, iid, org=None):
        return dict({"issue_id": iid, "state": "open", "decider": "owner", "decider_position": None, "rule": "ap.r",
                     "rule_version": "ap.r@0", "summary": "s"}, **({"org": org} if org else {}))

    def test_model_issues_org_all(self):
        import io
        import json
        from contextlib import redirect_stdout
        from unittest import mock
        import of_studio_cli
        per = {"acme": [self.issue("aaa111"), self.issue("same00")], "team": [self.issue("bbb222"), self.issue("same00")]}
        orgs = [{"name": "acme", "repo": "/nonexistent", "paths": []}, {"name": "team", "repo": "/nonexistent", "paths": []}]
        diag = lambda m, rows, a, b, context=None, label_rows=None: {"issues": per[m["org"]], "rules": [],
                                                                      "structure_keeper": m["org"] + "_org"}
        out = io.StringIO()
        with mock.patch.object(of_studio, "orgs", return_value=orgs), \
                mock.patch.object(of_studio_cli, "_rows", return_value=[]), \
                mock.patch.object(of_studio_cli, "_model", lambda args, rows: ({"name": args.org, "repo": "/nonexistent", "paths": []},
                                                                               {"org": args.org}, [])), \
                mock.patch.object(of_diagnose, "diagnose", diag), redirect_stdout(out):
            of_studio_cli.main(["model", "issues", "--org", "all", "--json", "--fresh"])
            got = json.loads(out.getvalue())
            out.seek(0), out.truncate()
            of_studio_cli.main(["model", "issues", "--org", "team", "--json", "--fresh"])
            one = json.loads(out.getvalue())
            out.seek(0), out.truncate()
            of_studio_cli.main(["model", "issues", "--org", "all", "--fresh"])
            table = out.getvalue()
        self.assertEqual([(i["org"], i["issue_id"]) for i in got["issues"]],
                         [("acme", "aaa111"), ("acme", "same00"), ("team", "bbb222"), ("team", "same00")])
        self.assertEqual(got["orgs"]["team"]["structure_keeper"], "team_org")
        self.assertEqual(set(one), {"issues", "rules", "structure_keeper", "source", "computed_at"})   # the digest reads issues
        self.assertEqual(one["source"], "run")                                  # no render file: one diagnose run each
        self.assertTrue(table.startswith("ORG"))
        self.assertIn("rules for team:", table)

    def _of(self):
        import importlib.machinery
        import importlib.util
        loader = importlib.machinery.SourceFileLoader("of_cli_issues", os.path.join(os.path.dirname(__file__), "..", "bin", "of"))
        of = importlib.util.module_from_spec(importlib.util.spec_from_loader("of_cli_issues", loader))
        loader.exec_module(of)
        return of

    @staticmethod
    def label_args(iid=None, org=None, label="true_positive", rule_version=None, file=None):
        import argparse
        return argparse.Namespace(action="label", id=iid, label=label, note=None, rule_version=rule_version,
                                  json=False, sender=None, org=org, file=file)

    def test_label_finds_the_issue_in_any_org(self):
        from unittest import mock
        import of_events
        import of_studio_cli
        of = self._of()
        listed = [self.issue("43b590d385f6", "team"), self.issue("6081a150e82b", "acme"), self.issue("6081a150e82b", "team")]
        calls = []

        def lookup(org, ids=(), log=None, run=True, fresh=False):
            calls.append((org, list(ids), run))
            return [i for i in listed if org == "all" or i["org"] == org], "render"
        env = {k: v for k, v in os.environ.items() if k not in ("CLAUDE_CODE_SESSION_ID", "CLAUDECODE", "OF_POSITION")}
        import of_asks_answer
        with mock.patch.object(of_studio_cli, "issues_for_label", lookup), mock.patch.object(of_events, "emit") as emit, \
                mock.patch.dict(os.environ, env, clear=True), mock.patch("builtins.print"), \
                mock.patch.object(of_asks_answer, "not_the_owner", lambda: None):   # the owner's own terminal
            of.cmd_issues(self.label_args("43b590"))
            self.assertEqual(calls[-1], ("all", ["43b590"], True))
            self.assertEqual(emit.call_args.kwargs["org"], "team")                 # the owner's label lands in the issue's org
            self.assertEqual(emit.call_args.args[1]["by"], "owner")
            with self.assertRaises(of.OfError) as e:
                of.cmd_issues(self.label_args("6081a150e82b"))
            self.assertIn("add --org", str(e.exception))
            of.cmd_issues(self.label_args("6081a150e82b", "acme"))
            self.assertEqual(calls[-1][0], "acme")
            self.assertEqual(emit.call_args.kwargs["org"], "acme")
            # an issue no longer open, named in full with its rule version and org: no diagnose run, the label written
            of.cmd_issues(self.label_args("ffff0000aaaa", "acme", "false_positive", "ap.coordination-gap@1"))
            self.assertEqual(calls[-1], ("acme", [], False))
            self.assertEqual(emit.call_args.args[1], {"issue_id": "ffff0000aaaa", "rule": "ap.coordination-gap",
                                                      "rule_version": "ap.coordination-gap@1", "label": "false_positive",
                                                      "by": "owner"})

    def test_a_label_that_would_not_count_is_refused(self):
        from unittest import mock
        import of_events
        import of_studio_cli
        of = self._of()
        listed = [dict(self.issue("43b590d385f6", "team"), affected=["ops_a"], decider_position="team_org",
                       structure_keeper="team_org")]
        lookup = lambda org, ids=(), log=None, run=True, fresh=False: (listed, "render")
        for by, ok in (("ops_a", False), ("ops_b", False), ("team_org", True)):
            with mock.patch.object(of_studio_cli, "issues_for_label", lookup), mock.patch.object(of_events, "emit") as emit, \
                    mock.patch.object(of, "_load_quiet", lambda by=by: [{"name": by, "holder": {"session": "s1"}}]), \
                    mock.patch.dict(os.environ, {"CLAUDE_CODE_SESSION_ID": "s1"}), mock.patch("builtins.print"):
                if ok:
                    of.cmd_issues(self.label_args("43b590"))
                    self.assertEqual(emit.call_args.args[1]["by"], "team_org")
                else:
                    with self.assertRaises(of.OfError) as e:
                        of.cmd_issues(self.label_args("43b590"))
                    self.assertIn("would not count", str(e.exception))
                    emit.assert_not_called()

    def test_only_the_owner_s_terminal_labels_as_the_owner(self):
        """of_review on PR 630: `by: owner` was written whenever the session id was unset, and --from took any
        position, so a position an issue names could dismiss it for good as the owner or as its keeper."""
        from unittest import mock
        import of_asks_answer
        import of_events
        import of_studio_cli
        of = self._of()
        listed = [dict(self.issue("43b590d385f6", "team"), affected=["ops_a"], decider_position="team_org",
                       structure_keeper="team_org")]
        looked = []
        lookup = lambda org, ids=(), log=None, run=True, fresh=False: looked.append(org) or (listed, "render")
        positions = [{"name": "ops_a", "holder": {"session": "s1"}}, {"name": "team_org", "holder": {"session": "s2"}}]
        clean = {k: v for k, v in os.environ.items() if k not in ("CLAUDE_CODE_SESSION_ID", "CLAUDECODE", "OF_POSITION")}

        def label(env, sender=None, terminal=False):
            args = self.label_args("43b590", label="false_positive")
            args.sender = sender
            with mock.patch.object(of_studio_cli, "issues_for_label", lookup), mock.patch.object(of_events, "emit") as emit, \
                    mock.patch.object(of, "_load_quiet", lambda: positions), mock.patch.dict(os.environ, dict(clean, **env), clear=True), \
                    mock.patch.object(of_asks_answer, "not_the_owner", lambda: None if terminal else "no terminal"), \
                    mock.patch("builtins.print"):
                try:
                    of.cmd_issues(args)
                except of.OfError as exc:
                    return str(exc), emit.call_args_list
                return None, emit.call_args_list
        err, emitted = label({})                                          # a cleared caller, no terminal
        self.assertIn("only from a terminal", err)
        self.assertEqual((emitted, looked), ([], []))                     # refused before any lookup
        err, emitted = label({"CLAUDECODE": "1"})                         # an agent's session without its id
        self.assertIn("no position is held by its session id", err)
        err, emitted = label({"CLAUDE_CODE_SESSION_ID": "s1"}, sender="team_org")   # ops_a claiming its keeper
        self.assertIn("holds ops_a, not team_org", err)
        err, emitted = label({"CLAUDE_CODE_SESSION_ID": "s1"})            # ops_a as itself: the issue names it
        self.assertIn("would not count", err)
        err, emitted = label({"CLAUDE_CODE_SESSION_ID": "s2"})            # the keeper from its own session
        self.assertEqual((err, emitted[0].args[1]["by"], emitted[0].kwargs["session"]), (None, "team_org", "s2"))
        err, emitted = label({}, terminal=True)                           # the owner's own terminal
        self.assertEqual((err, emitted[0].args[1]["by"], emitted[0].kwargs["session"]), (None, "owner", None))
        err, emitted = label({"OF_POSITION": "ops_a"}, terminal=True)     # an agent's variable: never the owner
        self.assertIn("no position is held by its session id", err)

    def test_label_a_batch_from_a_file(self):
        import tempfile
        from unittest import mock
        import of_events
        import of_studio_cli
        of = self._of()
        listed = [self.issue("43b590d385f6", "team"), self.issue("6081a150e82b", "team")]
        calls = []

        def lookup(org, ids=(), log=None, run=True, fresh=False):
            calls.append((org, list(ids), run))
            return listed, "render"
        env = {k: v for k, v in os.environ.items() if k not in ("CLAUDE_CODE_SESSION_ID", "CLAUDECODE", "OF_POSITION")}
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as fh:
            fh.write("# the week's labels\n43b590 true_positive\n\n6081a1 wrong_remedy the keeper owns it\n"
                     "ffff0000aaaa false_positive ap.coordination-gap@1 left the list\n0000 true_positive\n")
        import of_asks_answer
        with mock.patch.object(of_studio_cli, "issues_for_label", lookup), mock.patch.object(of_events, "emit") as emit, \
                mock.patch.dict(os.environ, env, clear=True), mock.patch("builtins.print"), \
                mock.patch.object(of_asks_answer, "not_the_owner", lambda: None):
            rc = of.cmd_issues(self.label_args(org="team", file=fh.name, label=None))
        os.unlink(fh.name)
        self.assertEqual(calls, [("team", ["43b590", "6081a1", "0000"], True)])   # one lookup for the whole file
        got = [c.args[1] for c in emit.call_args_list]
        self.assertEqual([(x["issue_id"], x["label"], x.get("note")) for x in got],
                         [("43b590d385f6", "true_positive", None), ("6081a150e82b", "wrong_remedy", "the keeper owns it"),
                          ("ffff0000aaaa", "false_positive", "left the list")])
        self.assertEqual(got[2]["rule_version"], "ap.coordination-gap@1")
        self.assertEqual(rc, 1)                                                   # 0000 matched nothing: said, not silent
        with self.assertRaises(of.OfError):
            of._label_entries(self.label_args("43b590", file="x"))               # an issue or a file, not both

    def test_the_render_keeps_the_open_issues_for_labelling(self):
        import tempfile
        from unittest import mock
        import of_studio_cli
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(of_studio, "_pages_dir", lambda: tmp), \
                mock.patch.object(of_studio, "orgs", lambda *a: [{"name": "team"}, {"name": "acme"}]):
            class D:
                org, now = "team", time.time()
                diagnosis = {"issues": [dict(self.issue("43b590d385f6", "team"), state="open"),
                                        dict(self.issue("1111", "team"), state="labelled")]}
            self.assertEqual(of_studio.write_issues(D()), 1)
            self.assertEqual([i["issue_id"] for i in of_studio.read_issues(["team"])], ["43b590d385f6"])
            self.assertIsNone(of_studio.read_issues(["team", "acme"]))           # one organization has no file
            self.assertIsNone(of_studio.read_issues(["team"], now=D.now + of_studio.RENDERS_DUE_S + 1))
            self.assertIsNotNone(of_studio.read_issues(["team"], now=D.now + 90 * 60))   # 90 min old, still the latest
            ran = []
            with mock.patch.object(of_studio_cli, "_rows", lambda since: []), \
                    mock.patch.object(of_studio_cli, "_open_issues", lambda a, n, rows, b: ran.append(n) or (n, [], {})):
                self.assertEqual(of_studio_cli.issues_for_label("team", ["43b5"])[1], "render")
                self.assertEqual(ran, [])
                self.assertEqual(of_studio_cli.issues_for_label("team", ["9999"])[1], "run")   # an id it does not hold
                self.assertEqual(of_studio_cli.issues_for_label("all", ["43b5"])[1], "run")    # acme has no render
                self.assertEqual(ran, ["team", "team", "acme"])
                self.assertEqual(of_studio_cli.issues_for_label("all", [], run=False), ([], "none"))
                self.assertEqual(of_studio_cli.issues_for_label("team", ["43b5"], fresh=True)[1], "run")

    def test_the_list_reads_the_render_and_runs_the_diagnose_only_without_it(self):
        """A user organization's structure keeper, 2026-11-24: `of issues list <id>` ran a diagnose per organization
        and printed nothing within two minutes on the founder's laptop, though the render held every id it asked."""
        import io
        import json
        import tempfile
        from contextlib import redirect_stderr, redirect_stdout
        from unittest import mock
        import of_studio_cli
        rule = {"version": "ap.r@0", "status": "fired", "issues": 2, "missing": [], "parts_blocked": {}, "notes": ["n1"]}
        now = time.time()

        class D:
            org, now = "team", time.time() - 600
            diagnosis = {"issues": [self.issue("43b590d385f6"), dict(self.issue("77aa00000000"), decider="structure_keeper",
                                                                     decider_position="team_org", summary="x" * 120),
                                    dict(self.issue("55bb00000000"), state="dismissed", label="false_positive"),
                                    dict(self.issue("66cc00000000"), rule_version="ap.r@1")],
                         "rules": [rule], "structure_keeper": "team_org"}
        label = {"event_id": "l1", "ts": of_model.iso(now - 60), "name": "of.issue_labelled", "org": "team",
                 "payload": {"issue_id": "43b590d385f6", "rule_version": "ap.r@0", "label": "false_positive"}}
        other = {"event_id": "l2", "ts": of_model.iso(now - 30), "name": "of.issue_labelled", "org": "team",
                 "position": "ops_z", "payload": {"issue_id": "77aa00000000", "rule_version": "ap.r@0",
                                                  "label": "false_positive", "by": "ops_z"}}
        lab = lambda n, iid, label, ago, rv="ap.r@0": {"event_id": n, "ts": of_model.iso(now - ago), "name": "of.issue_labelled",
                                                       "org": "team", "payload": {"issue_id": iid, "rule_version": rv, "label": label}}
        labels = [lab("l0", "55bb00000000", "false_positive", 86400 * 20), label, other,
                  lab("l4", "66cc00000000", "false_positive", 20)]   # on @0, which ap.r@1 carries
        ran, read, broken = [], [], []

        def rows(since, names=None, strict=False):
            read.append((since, names))
            if broken and strict:
                return None
            return list(labels) if names else []

        def run(cmd):
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = of_studio_cli.main(["model", "issues"] + cmd)
            return rc, out.getvalue(), err.getvalue()
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(of_studio, "_pages_dir", lambda: tmp), \
                mock.patch.object(of_studio, "orgs", lambda *a: [{"name": "team", "paths": []}]), \
                mock.patch.object(of_studio_cli, "_rows", rows), mock.patch.object(of_studio, "last_render", lambda *a, **k: None), \
                mock.patch.object(of_diagnose, "catalogue", lambda: {"rules": {"r": {"labels_carry_from": [0]}}}), \
                mock.patch.object(of_studio_cli, "_open_issues",
                                  lambda a, n, r, b: ran.append(n) or (n, [self.issue("99990000ffff", n)],
                                                                      {"rules": [], "structure_keeper": None, "computed_at": b})):
            rc, out, err = run(["--org", "team"])
            self.assertEqual((rc, ran), (0, ["team"]))                         # no file: one diagnose run
            self.assertIn("one diagnose run each follows", err)
            of_studio.write_issues(D())
            ran.clear()
            rc, out, err = run(["--org", "team", "--json"])
            got = json.loads(out)
            self.assertEqual((rc, ran, got["source"], got["structure_keeper"]), (0, [], "render", "team_org"))
            self.assertEqual(got["rules"], [dict(rule, issues=1)])            # one of its two dismissed since the render
            self.assertEqual([i["issue_id"] for i in got["issues"]], ["77aa00000000"])   # labelled false_positive since;
            # 55bb dismissed before the render stays so, and 66cc's label on @0 holds through labels_carry_from
            self.assertEqual(got["issues"][0]["label_not_counted"]["by"], "ops_z")    # ops_z may not label it: still open
            self.assertEqual(read[-1][1], ("of.issue_labelled",))              # only the labels, never the window
            rc, out, err = run(["--org", "team"])
            self.assertTrue(out.startswith("RULE"))
            self.assertIn("note ap.r@0: n1", out)
            self.assertIn("as the page render diagnosed them at", out)
            rc, out, err = run(["--org", "team", "--decider", "owner", "--json"])
            self.assertEqual(json.loads(out)["issues"], [])
            rc, out, err = run(["--org", "team", "--id", "77aa"])              # by id: the issue in full
            self.assertEqual((rc, ran), (0, []))
            self.assertTrue(out.startswith("77aa00000000  ap.r@0  team  decider team_org"))
            self.assertIn("x" * 120, out)
            self.assertIn("label not counted: false_positive by ops_z", out)
            self.assertNotIn("RULE", out)
            rc, out, err = run(["--org", "team", "--id", "43b5"])              # held, but labelled since: no run, said
            self.assertEqual((rc, ran), (1, []))
            self.assertIn("no open issue 43b5", err)
            rc, out, err = run(["--org", "team", "--id", "9999"])              # an id the render does not hold: a run
            self.assertEqual((rc, ran), (0, ["team"]))
            self.assertIn("99990000ffff", out)
            ran.clear()
            rc, out, err = run(["--org", "team", "--fresh", "--json"])
            self.assertEqual((ran, json.loads(out)["source"]), (["team"], "run"))
            self.assertNotIn("follows", err)
            ran.clear()
            labels.append(dict(lab("l5", "55bb00000000", "true_positive", 10), payload=dict(
                lab("l5", "55bb00000000", "true_positive", 10)["payload"], by="owner")))
            got = json.loads(run(["--org", "team", "--json"])[1])              # a later label opens a dismissed one
            self.assertEqual(([i["issue_id"] for i in got["issues"]], got["rules"][0]["issues"], ran),
                             (["77aa00000000", "55bb00000000"], 2, []))
            self.assertEqual(got["issues"][1]["label"], "true_positive")
            broken.append(1)                                                   # the labels cannot be read: a run
            rc, out, err = run(["--org", "team", "--json"])
            self.assertEqual((ran, json.loads(out)["source"]), (["team"], "run"))
            self.assertIn("the labels could not be read", err)
            self.assertIsNone(of_studio_cli._labels_of({"name": "team", "paths": []}))   # so a run keeps its window's
            broken.clear()
            ran.clear()
            with mock.patch.object(of_studio, "orgs", lambda *a: [{"name": "acme", "paths": []}, {"name": "team", "paths": []}]):
                rc, out, err = run(["--json"])                                 # no --org: the last listed, as before
                self.assertEqual((ran, json.loads(out)["source"]), ([], "render"))
            with redirect_stderr(io.StringIO()):
                self.assertEqual(of_studio_cli.main(["model", "works", "--id", "x"]), 2)
            with open(of_studio.issues_path("team")) as fh:                    # a file written before the rules were kept
                doc = json.load(fh)
            doc.pop("rules")
            with open(of_studio.issues_path("team"), "w") as fh:
                json.dump(doc, fh)
            ran.clear()
            rc, out, err = run(["--org", "team", "--json"])
            self.assertEqual((ran, json.loads(out)["source"]), (["team"], "run"))


class FlowMeasureTest(unittest.TestCase):
    """The flow analyst's series (docs/onboarding-practice.md §5, fl-v0): a value or a gap naming the missing input
    (of_onboarding, 2026-11-11: the oracle of lab-onboarding-v0's check C5)."""
    A, B = "2026-11-04T00:00Z", "2026-11-06T00:00Z"
    DOC = DelegationTest.DOC

    def series(self, fl):
        return {s["key"]: s for s in fl["series"]}

    def commit(self, i, sha, at):
        return ev(i, at, "of.work_record", None, {"source": "git", "unit": "commit", "repo": "shop", "sha": sha, "merged_at": at})

    def pr(self, i, n, opened, merged, author="dev"):
        return ev(i, merged, "of.work_record", None, {"source": "gh", "repo": "o/shop", "number": n, "author": author,
                                                      "created_at": opened, "merged_at": merged})

    def test_before_onboarding_commits_only(self):
        m = of_model.build({"positions": [], "systems": {}}, [], at=self.B)
        rows = [self.commit(1, "a1", "2026-11-04T10:00Z"), self.commit(2, "a2", "2026-11-04T11:00Z"),
                self.commit(3, "a2", "2026-11-04T11:00Z")]                     # imported twice: one commit
        fl = M.flow(m, rows, self.A, self.B)
        s = self.series(fl)
        self.assertEqual(fl["commits_from_git"], 2)
        for k in ("merged_prs_per_day", "pr_lead_time_h", "merged_prs_per_prompt"):
            self.assertIsNone(s[k]["value"])
            self.assertIn("no of.work_record from GitHub", s[k]["gap"])
        self.assertEqual(s["agents_at_once"]["gap"], "no of.turn_end")
        self.assertEqual(s["head_prompts_per_day"]["gap"], "no of.human_prompt")
        self.assertIn("no unit owner below the head", s["settled_below_share"]["gap"])
        self.assertEqual(s["wait_h"]["gap"], "no of.state_declared")
        self.assertEqual([x["measure"] for x in fl["never_collected"]],
                         ["process time, %C&A, activity ratio, rolled %C&A", "work outside GitHub and git",
                          "the share of people who record their sessions"])
        self.assertEqual(fl["silent_days"], ["2026-11-05"])
        self.assertEqual(fl["partial_days"], [])

    def test_series_values(self):
        m = of_model.build(self.DOC, [], at=self.B)
        decl = lambda i, ts, sid, to, **kw: ev(i, ts, "of.agent_question", sid, dict(
            {"detected_by": "declared", "source": "declared", "to": to, "questions": [{"question": "go?"}]}, **kw))
        rows = [
            self.pr(1, 7, "2026-11-04T08:00Z", "2026-11-04T10:00Z"), self.pr(2, 7, "2026-11-04T08:00Z", "2026-11-04T10:00Z"),
            self.pr(3, 8, "2026-11-04T09:00Z", "2026-11-04T13:00Z"), self.pr(4, 9, "2026-11-04T12:00Z", "2026-11-04T12:01Z", "app/mergify"),
            prompt(10, "2026-11-04T10:00Z", "s-op", "do it"),                   # opens s-op's turn
            ev(11, "2026-11-04T10:12Z", "of.turn_end", "s-op"),                 # buckets 10:00, 10:05, 10:10
            ev(12, "2026-11-04T10:07Z", "of.turn_end", "s-k8s"),                # no prompt recorded: its own bucket
            decl(20, "2026-11-04T11:00Z", "s-k8s", "plat_owner", from_position="k8s_keeper"),
            decl(21, "2026-11-04T11:30Z", "s-k8s", "plat_owner", from_position="k8s_keeper"),
            ev(22, "2026-11-04T12:00Z", "of.agent_question", None,
               {"detected_by": "declared", "source": "escalated", "from_position": "k8s_keeper", "to": "founder",
                "escalated_from": "e20", "questions": [{"question": "go?"}]}, position="plat_owner"),
            ev(30, "2026-11-04T09:00Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "waiting",
                                                                       "waiting_on": "k8s_keeper"}),
            ev(31, "2026-11-04T10:00Z", "of.state_declared", "s-op", {"position": "bot_operator", "state": "working"}),
        ]
        fl = M.flow(m, rows, self.A, self.B)
        s = self.series(fl)
        self.assertEqual(s["merged_prs_per_day"]["value"], 1.0)               # 2 pull requests in 2 days; the bot's apart
        self.assertEqual(s["merged_prs_per_day"]["detail"], {"merged": 2, "bots_left_out": 1})
        self.assertEqual(s["pr_lead_time_h"]["value"], 4.0)                   # 2 h and 4 h: the baseline's floor(p·n) element
        self.assertEqual(s["agents_at_once"]["value"]["mean_working"], round(4 / 3, 2))
        self.assertEqual(s["agents_at_once"]["value"]["peak"], 2)
        self.assertEqual(s["head_prompts_per_day"]["value"], 0.5)
        self.assertEqual(s["merged_prs_per_prompt"]["value"], 2.0)
        self.assertEqual(s["settled_below_share"]["value"], 0.5)              # 2 asks reached plat_owner, 1 went up
        self.assertEqual(s["settled_below_share"]["detail"]["unit_owners"], ["plat_owner"])
        self.assertEqual(s["wait_h"]["value"]["peer"], 1.0)
        self.assertTrue(all(x["gap"] is None for k, x in s.items() if k not in ("answer_median_min",)), s)
        self.assertEqual(s["answer_median_min"]["gap"], "no answered ask")

    def test_cli_prints_values_and_gaps(self):
        import io
        from contextlib import redirect_stdout
        from unittest import mock
        import of_studio_cli
        m = of_model.build({"positions": [], "systems": {}}, [], at=self.B)
        rows = [self.commit(1, "a1", "2026-11-04T10:00Z")]
        out = io.StringIO()
        with mock.patch.object(of_studio_cli, "_model", return_value=({"name": "acme"}, m, rows)), \
                mock.patch.object(of_studio_cli, "_rows", return_value=rows), redirect_stdout(out):
            of_studio_cli.main(["model", "measures", "--org", "acme", "--from", self.A, "--to", self.B])
        text = out.getvalue()
        self.assertIn("gap: no of.work_record from GitHub", text)
        self.assertIn("(1 commits from git in the window", text)
        self.assertIn("gap: process time, %C&A", text)

    def test_spend_note_labels_api_estimates_accurately(self):
        api_note = of_studio._spend_note({"month": "2026-11", "computed_at": 1793534400, "complete": True,
                                          "billing": {"mode": "api", "api_accounts": 1}})
        self.assertIn("estimated API spend (from model price table)", api_note)
        self.assertNotIn("billed API spend", api_note)
        mixed_note = of_studio._spend_note({"month": "2026-11", "computed_at": 1793534400, "complete": True,
                                            "billing": {"mode": "mixed", "api_accounts": 1, "subscription_accounts": 1}})
        self.assertIn("estimated API spend (from model price table)", mixed_note)
        self.assertNotIn("billed API spend", mixed_note)
