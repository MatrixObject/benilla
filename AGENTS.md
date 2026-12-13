# benilla

> **接手先读 `D:\bnlogs\HANDOVER.md`** — 这条 lane 与 nezha 宿主、benilla-wotlk(3.3.5) 三条树的现场：
> 未提交的临时探针、未复测的修复、335 的性能账与已否决的方向、构建/部署/探测命令。

A from-scratch World of Warcraft 1.12.1 client in Rust and Bevy. The reference client is the
spec: benilla is a faithful, modern implementation of it, not a place to get creative.

Read, in this order:

1. `docs/METHOD.md` — the rules and how we work. Binding for every session.
2. `docs/MAP.md` — what is built right now, generated from the code. Orient here before
   touching anything.
3. `docs/CONTRIBUTING.md` — what gets in and how a change is judged.

What the real client does comes from [benilla-re](https://github.com/samwhosung/benilla-re), the
reverse engineering of 1.12.1, before you build: clone it beside this repo and grep it, or look an
address up at `https://samwhosung.github.io/benilla-re/?0x5e6853`. `docs/CONTRIBUTING.md`, "The
reference", says how to read it and what to do when it has a gap.

The rest of the root is code and data: `crates/` the workspace, `reference/` benilla-re's
tables vendored at a pinned commit, which the tests check against, `scripts/` the gates and
instruments, `third_party/` vendored code.

@docs/METHOD.md
