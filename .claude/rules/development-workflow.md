# How changes are built

Every change to this repository (code, docs, CI) follows these steps. They're loaded into every Claude Code session
automatically; people follow them too.

## 1. A branch, never `main`

Branch from an up-to-date `main` (`git fetch` and fast-forward first) with a type prefix: `feature/`, `bugfix/`,
`hotfix/` (an urgent fix to a published release), `refactor/`, `docs/`, `chore/` (tooling, dependencies, CI),
`test/`. Then a short kebab-case name: `feature/upstream-tls`.

**Never commit or push to `main` directly.** No exceptions: not for a typo, a version bump, a revert or a hotfix.
Never force-push `main`. Changes reach `main` only by squash-merging a pull request whose CI checks are all green.
Before the first commit, check the branch (`git branch --show-current`).

## 2. Plan first

For anything beyond a small, obvious fix, write a plan and get the user's approval before building.

## 3. Two or three cycles of build, test, review

Each cycle is:

1. **Build.** Implement, or fix what the previous review found.
2. **Test.** CLAUDE.md, "Build & test". Everything must be green, and new behaviour must come with tests.
3. **Review.** Run `/code-review xhigh` on the branch against `main`. Fix every confirmed finding. For a finding you
   don't fix, write down why.

Run at least two cycles and at most three. From cycle 2 on, a review with no **blocking** findings ends the loop. A
finding is blocking when:

- it breaks a rule in CLAUDE.md, "Rules the gate keeps";
- it lets an agent read without paying, or breaks the site the gate protects;
- it changes behaviour for sites already running a published version; or
- it can lose money or data.

Non-blocking findings go on `TODO.md`, each with a line on why it waits.

## 4. When it doesn't converge, ask

Stop and tell the user before going on if a fourth cycle would be needed, or a finding changes the agreed scope or
design. Tell them what's left, why, the options, and your recommendation. Don't continue without their answer.

## 5. Merge only when green

Push the branch and open a pull request. Squash-merge it only when every CI check on it is green and the last review
is clean. A red or still-running check means no merge: fix it on the branch and push again. Merging doesn't publish
anything. Say in the pull request what changes for sites running the gate once it's released.

## 6. Releases

A release is a tag `v<version>` on `main` (`.github/workflows/release.yml`): every check runs again, then the image goes
to `ghcr.io/stilebase/gate` and the binaries, with their SHA-256, to the GitHub release. The version is set in
`Cargo.toml` by a pull request first; the tag must match it. Only a maintainer pushes a release tag, and Claude never
does without being asked for that release. A version with a suffix (`0.2.0-rc.1`) is a pre-release: no `latest`, no
`<major>.<minor>`.

## 7. Report

At the end, tell the user: how many cycles ran, the findings fixed and not fixed (with why), the test results, the
pull request link, and anything they have to do themselves.
