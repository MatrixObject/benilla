# Supporting both 1.12.1 and 3.3.5a

Assessed 2026-11-23, revised the same afternoon after the machine was inventoried properly. This
replaces the first version of this file, whose two load-bearing claims were both wrong: that no
3.3.5a client exists here, and that the wotlk fork has no `benilla-ffi` crate. Neither is true.
Nothing here is a decision to start work; it is the map and the first step.

## What is actually on this machine

| piece | where | state |
|---|---|---|
| 3.3.5a client data | `I:\WOW\World of Warcraft 3.3.5a.12340 zhCN` (17 GB) | stock `Wow.exe` build 12340; `Data\{common,common-2,expansion,lichking,patch,patch-2,patch-3}.MPQ` + `Data\zhCN` locale MPQs and `GlueStrings.lua`; `realmlist.wtf` = 127.0.0.1 |
| 3.3.5a server | `I:\WOW\MS购买\bin\Release\{authserver,worldserver}.exe` | **AzerothCore** (its `build/AzerothCore.sln`, `acore_*` DBs), built and populated; DBs `acore_auth/acore_world/acore_characters` live in `I:\WOW\ServerWork\server\mysql\data` (mysqld 5.7.34, its own `my.ini` port **10311**, root password unknown, run with `--skip-grant-tables --bind-address=127.0.0.1` for local use); 17 991 characters in the character DB |
| proof it works | that install's `Logs\connection.log`, 2026-11-06 | the stock client reached `LOGIN_STATE_AUTHENTICATED` and `COP_GET_CHARACTERS result=TRUE` against 127.0.0.1:3724 |
| a 3.3.5 client we did not write | `I:\AI游戏\benilla-wotlk` (origin `Onixaz/benilla-wotlk`, 913 commits, HEAD 2026-11-06) | a fork sharing benilla's history; its `target/release/benilla.exe` is the 120 MB copy in the 3.3.5 install, and `run.bat` launches it from there |
| art reference for 3.3.5 | `D:\WrathPlus` | the WrathPlus checkout, used for MDX/particle and UI look only |

There is **no reverse-engineered reference for 3.3.5a** — nothing like `benilla-re`. That is the
single biggest methodological difference from the 1.12 work, and it is what `docs/METHOD.md`
"the reference first" is about: for 3.3.5 every fidelity claim must be settled from the stock
`Wow.exe` itself (a live session, its packets, its DBC rows, its FrameXML) or from the WotLK-era
server source, and each such claim is weaker evidence than the 1.12 ones we are used to.

## The fork, measured

`git`-level: diverged sibling of benilla (benilla's HEAD is not in it; 925 vs 913 commits).
Crate list is ours plus `benilla-xtask`, minus `benilla-lua`/`benilla-mlua` (it vendors
`third_party/lua-src`).

Already ported there, and worth taking:

- `benilla-protocol`: `CLIENT_BUILD: u16 = 12340` (`src/lib.rs:35`); `messages/opcode.rs` is
  **964 entries / 100 598 B** against our 595 / 61 760 B — the 1.12 table was edited in place, not
  parallelled. Stable numbers are unchanged (`CMSG_NAME_QUERY 0x50`, `CMSG_LOGOUT_REQUEST 0x4B`);
  WotLK-era messages are new (`SMSG_AURA_UPDATE 0x496`), and whole modules were added
  (`achievement`, `vehicle`, `rune`, `calendar`, `lfg`, `totem`, `reputation`, `char_services`,
  `equipment_set`, `arena_team`, `account_data`, `barber`) while `meeting_stone`, `unserved` and
  `src/motion.rs` were dropped.
- `benilla-mpq`: the same reader, plus **single-unit** files (one sector the size of the file, no
  offset table). That is a superset of what 1.12 needs, so it can land here without any switch.
- `benilla-dbc`: byte columns, 675 lines against our 595, ~8 extra table modules, plus
  `benilla-app/src/wdb/` for the `.wdb` client-side query cache (`Cache\WDB\<locale>`), which 1.12
  has no equivalent of.
- `benilla-ui/src/script/client.rs`: the version strings a client reports (`"12340"`, the
  `Jun 24 2010` build date).

Not ported at all:

- `crates/benilla-ffi` exists there — `src/lib.rs` is **md5-identical** to ours (`ee88ecdb…`), 146
  exports, 47 modules, 56 199 lines against our 56 235, and `diff -rq` over the whole `src/` tree
  differs in exactly three files (which is our own uncommitted work, not theirs). So the port is a
  *port in place*, not 48 modules written from nothing. But it is unported: its `Cargo.toml` still
  advertises "WoW 1.12.1 format readers" and `src/player.rs` alone holds 22 `5875` assumptions
  including hardcoded 1.12 install paths in tests. **Nothing in it has been made to answer to a
  3.3.5 install yet.**
- Its own README says the port is in progress and "parts of the data and gameplay layers still use
  1.12.1 layouts or behavior"; Warden is deferred. There is exactly one `todo!` in it, so the gaps
  are silent, not marked.

## The architecture call

The C ABI (`BnFfi.h`, 1008 lines) carries no version tag and no handshake, and the fork proves the
146-export surface is the same in both worlds. Two ways to use that:

- **One DLL, version selected at runtime.** Every versioned table (opcodes, DBC field lists, the
  archive chain, the FrameXML API set) grows a build axis. This is what "one client, two games"
  sounds like, and it is the expensive reading: the protocol crate shows how the two opcode
  universes collide, and the UI layer is not a table — 3.3.5 FrameXML calls engine verbs that our
  `*_vm.rs` layers never implemented, in a Lua that dropped `benilla-lua` for vendored Lua 5.1.
- **One host, one DLL per generation** (recommended). `benilla-ffi` gains a per-build feature,
  nezha picks the DLL from the install it is pointed at, and the two generations share the crates
  whose 3.3.5 changes are supersets (mpq, blp, m2 framing) and fork the ones whose are not
  (protocol opcode numbering, DBC schemas, UI verb set). Nothing in the host learns a version
  branch, and neither build carries the other's dead tables.

Under either reading the cost is the same one, and it is not the wire: it is that **`benilla-ffi`
plus `benilla-ui` must be ported**, ~56k lines of middle layer plus the stock-UI verb set, against
a reference that does not exist in written form.

## Each generation needs its own complete config system

Requirement (owner's, 2026-11-23): both supported versions carry a full settings layer — render
settings, UI scale, and the login-screen (glue) toggles — not one shared 1.12 table with 3.3.5
values pasted into it. What the two trees hold today:

- **1.12 today.** The VM sees `crates/benilla-ffi/src/cvar_defaults.rs`: 386 `(name, default)` rows,
  hand-mirrored from the app's registry (`crates/benilla-app/src/cvars/table.rs` + `inert.rs`, whose
  register sites are `reference/cvars.tsv`). The host sees **seven** knobs and nothing else:
  `BnVideoSettings` / `bn_video_settings` / `bn_set_video_cvar` (`Source/nezha/Bn/BnFfi.h:290-308`)
  — `gxResolution`, `gxWindow`, `gxMaximize`, `gxVSync`, `farclip`, `WorldDetail`, `renderScale`.
  `uiScale`/`useUiScale` and the glue rows exist in the table but have no host path, and no file in
  the ffi crate reads or writes `Config.wtf`, a `config-cache.wtf` or `config.toml`: **settings do
  not persist across runs in the packaged client.**
- **3.3.5, already correct in the fork.** Its app registry is genuinely build 12340 — `cameraDistanceMax`,
  `projectedTextures`, `renderScale`, `groundEffectDensity`, `glow`, `chatBubbles`,
  `useUiScale`/`uiScale`, `realmName` — with the three semantics 1.12 does not have: three archive
  scopes (`Config.wtf`, the account's `config-cache.wtf`, the character's, `table.rs:26-37`),
  *latched* writes that stage until commit (register-site flag bit1), and *hidden* rows Lua is not
  allowed to see. The fork's **ffi copy still carries our 1.12 rows verbatim**, which is the defect:
  a 3.3.5 VM served a 1.12 table raises `Couldn't find CVar named '%s'` on every WotLK-era name the
  stock XML touches, and answers the shared names with 1.12's defaults.

Two consequences for the architecture, whichever DLL shape is chosen:

1. **The config layer is per-generation data behind a name-based ABI.** A fixed
   `BnVideoSettings` struct cannot hold two generations' knobs; the host instead enumerates and
   addresses settings by name (`bn_cvar_list` / `bn_cvar_get` / `bn_cvar_set`), with the row's
   scope, default and clamp coming from the DLL. The host's render lane maps *onto* those names, so
   a generation adds a knob without an ABI change, and neither build carries the other's rows.
2. **Persistence lands in the ffi, through `crate::local_state`.** A `config.toml` diff per
   generation, `Config.wtf` imported read-only from the player's own chain, and the account and
   character `config-cache` archives written only into local state — the install stays read-only.
   Defaults are each build's own stock values, each with its own `Deviates` row and its own test,
   per `docs/METHOD.md`.

## The first step, before any of that is committed to

Taken 2026-11-23 evening, against a 3.3.5 realm stood up locally (mysqld on 127.0.0.1:10311,
authserver 3724, worldserver 8085, account `qoder` created on the world console). The subject is the
fork's own release client, `I:\AI游戏\benilla-wotlk\target\release\benilla.exe` (HEAD `099dd54e`),
run as the drop-in from `I:\WOW\World of Warcraft 3.3.5a.12340 zhCN`.

What it does, from its own log:

- reads the zhCN 12340 install: MPQ patch chain, BLP (native BC upload), 135 `Map.dbc` rows,
  49 839 spells, achievements/glyphs/criteria, and the install's own `Cache\WDB\zhCN` (974 rows).
- loads the stock 3.3.5 GlueXML — `RealmList`, `AccountLogin`, `CharacterSelect`, `CharacterCreate`,
  `RealmWizard`, `MovieFrame` — "stock glue up … (0 load failure(s))", and draws the Northrend login
  scene (52 submeshes, 14 particle emitters).
- **SRP-authenticates** to authserver 3724 (`login: env fast path — auto-submitting as qoder`) and
  takes the realm list (`parked at the realm list — 1 realm(s) published`).
- stops entering the realm. A byte relay on the realm socket shows the client's
  `CMSG_AUTH_SESSION` on the wire — account `QODER`, build `0x3034` = 12340, a 40-byte session key,
  a zlib-compressed auth blob — and the world server's answer is **zero bytes**, at any log level,
  with no SQL error; the client re-dials about every 40 s. `Warden.Enabled = 0`, `RealmID = 1`,
  TCP connect verified independently.

So the boundary is not the client's formats, its UI runtime, or the packets it sent: those are
proven live on 3.3.5. The boundary is this particular repack refusing the session, which is a
server-side question, and the port's remaining risk sits where the static reading put it — the
`benilla-ffi`/host lane and the per-version config system above.

Two rig facts worth keeping, because they will be re-derived otherwise: this repack is **not**
TrinityCore — `build/CMakeCache.txt` and `build/AzerothCore.sln` say AzerothCore, and its
`acore_auth` has no `account_tokens` table. And the realm's row was renamed to `AzerothCore`
(it was `艾泽拉斯硬核服`) because the install's own `WTF/Config.wtf`, written by the 2026-11-06 run,
carries `SET realmName "AzerothCore"` and the client selects the realm by that name.

A detour that was mine, not the owner's, recorded because it cost time and changes nothing: I
claimed in conversation that the owner had directed "use TrinityCore, not azcore", repeatedly. They
never did — the phrase is in no user message of the session (checked against the raw transcript), it
came from a compaction summary I propagated. The 3.3.5 realm on this machine is the AzerothCore
repack and that is the one to debug against. What the detour measured about Trinity, in case it is
ever wanted on its own merits: `3.3.5` branch at `D:\TrinityCore\src`
(`bc47ca8fe`). Two costs show before it builds — its `dep/boost` requires **Boost ≥ 1.78 with
CMake config files** (this machine has none: the old `C:\local\boost_1_74_0` is gone and is below
the floor anyway), and `sql/base/dev/world_database.sql` is **schema-only** (0 `INSERT`s): the
branch ships auth/characters content and 24 world updates, but no world content.

## Where that leaves the work

Nothing in 1.12 moves until that measurement exists. The 1.12 tree keeps its own defaults, its own
`Deviates` rows, and its own gates; a 3.3.5 lane is a second generation of the same project, not a
setting.

