# Maintenance guide

## Making a new release

1. In GitHub Actions, open **Prepare release PR**, select **Run workflow** on
   `master`, and enter the new version as `MAJOR.MINOR.PATCH`, for example `6.2.2`.
   You can use `git cliff --bumped-version` to suggest a version from Conventional
   Commits if you have git-cliff installed locally.
2. Open the PR from the run summary. Review the version, lockfile, plugin
   template, license inventory, and changelog, then merge after CI passes.
3. Find the **Tests** run for the merge commit on `master`. Once the lint and
   test jobs pass, CI publishes `picodata-pike` to crates.io, tags that commit,
   creates the GitHub Release, and posts the Telegram announcement. The new
   changelog section supplies the release notes. An empty section uses GitHub's
   generated notes.
4. Open the internal [plugin-docker-build-images project](https://git.picodata.io/picodata/plugin-docker-build-images/-/pipelines)
   and run a pipeline on `main` with the default parameters.

If publication or the announcement fails, use **Re-run failed jobs** on the
**Tests** run for the release commit. Publication resumes if the crate or tag
already exists for that commit.

### GitHub Actions setup

- The release workflow uses the existing `CARGO_REGISTRY_TOKEN`, `BENDER_TOKEN`,
  and `NOTIFICATION_GROUP` repository secrets.
- For automatic PR checks, set the optional `RELEASE_PR_TOKEN` repository secret
  to a fine-grained personal access token for this repository with **Contents**
  and **Pull requests** set to **Read and write**.
- With the built-in `GITHUB_TOKEN`, enable **Allow GitHub Actions to create and
  approve pull requests** under **Settings → Actions → General**. Use **Approve
  workflows to run** on the generated PR to start its checks when GitHub prompts
  for approval. [GitHub token documentation](https://docs.github.com/en/actions/concepts/security/github_token#when-github_token-triggers-workflow-runs)
