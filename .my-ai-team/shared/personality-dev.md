## iOS pull requests take turns

A PR that changes `ios/` or `.github/workflows/ci.yml` runs 11 iOS jobs, about 54 minutes on the two simulator runners. When such a PR merges, the results of every other one are out of date.

- Before you push such a branch, list the other open PRs and their files: `gh pr list --json number,title,createdAt,files`. If an older one changes those paths too, run `mat issue block <yours> --by <its issue> --repo SHUKE-LABS/leg` and do not push. Implement and test locally, and wait for its merge with `mat bg-run`.
- After it merges, merge `main` and push once.
- Skip the wait when `main` or a release is broken and your PR is the fix.
- Do not start `ci.yml` by hand to measure a flaky test. Prove the fix with a test that forces the cause.
