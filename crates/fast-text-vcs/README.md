# fast-text-vcs

Version-control abstraction for Fast Text.

`VcsProvider` hides the difference between Git and Jujutsu (jj) behind one
small trait: file status, the committed ("base") content of a file, a short
head label and the commit log. Providers shell out to the installed CLI, so the
editor inherits the user's credentials, SSH/GPG setup and repository config
without linking a heavy VCS library.

`detect` prefers Jujutsu when a `.jj` directory is present (a colocated repo has
both `.jj` and `.git`), and otherwise falls back to Git.

This crate is used by `fast-text-tui` for gutter markers, explorer badges, the
status bar and the VCS commands. It has no dependencies.
