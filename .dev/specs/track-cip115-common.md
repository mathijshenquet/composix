# CIP-115 tracks: shared rules

Read `cips/accepted/0115-host-lifecycle.md` in full, then `AGENTS.md`.

- This repository is public. Write neutrally: no user, company, host or use
  case behind a requirement, in code, tests, commits, PR text or LOG.
- No attribution lines in commits or PR text.
- Stay inside your files. Another track edits the others at the same time.
  If you need a change there, report it instead of making it.
- Keep your LOG at `.dev/scratch/LOG.md`. Check with `git check-ignore` first;
  if it is not ignored, choose a place that is. Never commit it.
- Add a FRICTION section to it: what you guessed wrong, which error misled you.
- Run tools through `devenv shell --`. Large output goes under
  `/scratch/$USER/composix/<track>/`.
- Gates: `cargo fmt --check`, clippy with warnings denied,
  `cargo test --workspace`, `bash scripts/check-source-size.sh`, and the VM
  scenarios you add or touch. Not the full VM matrix. Report observed exit
  codes, never a piped one. At most one VM test at a time.
- Known red on this host before you start: four `cix run --user` tests and one
  that expects `id` in `/usr/bin:/bin`. They are being fixed on main; do not
  touch them.
- Commit in coherent steps. Push, and open a DRAFT pull request after the first
  one; keep its verification status honest. Do not merge.
- Update the affected rows in `docs/docker.md` and `docs/corpus.md`.
- A new product decision is not yours: report it with your recommendation.
