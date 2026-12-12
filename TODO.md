# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

The proxy itself: everything in SPEC.md, section 12 included, with the conformance cases run against the real binary.
Then the image's `HEALTHCHECK` (`stilebase-gate health --live`), the release workflow (the image to GHCR, the binaries
with their SHA-256 on the GitHub release, on tags `v*`), and the install guide for each setup.
