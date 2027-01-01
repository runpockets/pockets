"""Check routing, target coverage and artifact names for both release paths."""

import unittest

from release_matrix import release_matrix


class ReleaseMatrixTests(unittest.TestCase):
    def mac_jobs(self, **overrides):
        env = {
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v1.2.3",
            "GITHUB_SHA": "a" * 40,
            "GITHUB_RUN_ID": "123",
            "LOCAL_MACOS_SHA": "",
            "MACOS_RUNNER": "",
        }
        jobs = release_matrix({**env, **overrides})["include"]
        self.assertEqual(len({job["name"] for job in jobs}), len(jobs))
        self.assertCountEqual(
            [target for job in jobs for target in job["targets"].split(",")],
            ["aarch64-apple-darwin", "x86_64-apple-darwin",
             "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"],
        )
        return [job for job in jobs if job["name"].startswith("macos")]

    def test_hosted_targets_can_run_in_parallel(self):
        jobs = self.mac_jobs()
        self.assertEqual([j["os"] for j in jobs], ["macos-26-intel"] * 2)
        self.assertEqual([j["targets"] for j in jobs],
                         ["aarch64-apple-darwin", "x86_64-apple-darwin"])
        override = self.mac_jobs(MACOS_RUNNER="macos-26")
        self.assertEqual([j["os"] for j in override], ["macos-26"] * 2)

    def test_exact_opt_in_requests_only_one_disposable_vm(self):
        jobs = self.mac_jobs(LOCAL_MACOS_SHA="a" * 40, MACOS_RUNNER="macos-26")
        self.assertEqual(jobs, [dict(name="macos", os="pockets-mac-123",
                                     targets="aarch64-apple-darwin,x86_64-apple-darwin")])

    def test_other_commits_refs_and_events_stay_hosted(self):
        for changes in [
            {"LOCAL_MACOS_SHA": "b" * 40},
            {"LOCAL_MACOS_SHA": "a" * 40, "GITHUB_REF": "refs/heads/main"},
            {"LOCAL_MACOS_SHA": "a" * 40, "GITHUB_EVENT_NAME": "pull_request"},
        ]:
            with self.subTest(changes=changes):
                self.assertEqual(self.mac_jobs(**changes), self.mac_jobs())


if __name__ == "__main__":
    unittest.main()
