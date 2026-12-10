# Changelog

All notable changes to this project will be documented in this file. See [standard-version](https://github.com/conventional-changelog/standard-version) for commit guidelines.

## [Unreleased]


### Added
- `{asin}` (restored) and `{release_id}` (new) job-resolver tokens, with
  `resolver_version` bumped to `"2"` (`schema_version` stays 1). `{asin}` is
  the book's Audible ASIN — the supplied `asin` in supplied mode (used as-is,
  never looked up), the response ASIN for audnexus, and the
  external-ASIN-resolved id for audiobookdb (absent when an ASIN-shaped id
  fell through to the internal book endpoint) — and is distinct from
  `{metadata_id}` and `{book_id}`. `{release_id}` is the selected
  AudiobookDB release id: an explicit `release_id` pin, else the
  matched/first-release fallback in `audiobookdb` provider mode (kept even
  when the release detail fetch fails nonfatally), else the supplied
  `release_id` in supplied mode. Absent values contribute no path segment,
  and the legacy `-p`/`--path-format` path is unchanged.
- Optional `asin` and `release_id` on `input_supplied` for `--job` runs:
  naming data for the `{asin}` and `{release_id}` tokens, used as-is with no
  catalog lookup and no authentication; a blank value is treated as absent.
- Optional `metadata_id` on `input_supplied` for `--job` runs: the caller's
  naming id for the `{metadata_id}` token, used as-is with no catalog lookup
  and no authentication; a blank value is treated as absent. Supplied mode
  no longer leaves `{metadata_id}` always empty, and the id stays distinct
  from `{book_id}`, `{asin}`, and `{release_id}`. In provider mode the
  looked-up id stays authoritative. The public field also breaks exhaustive
  Rust `SuppliedInput` struct literals: set `metadata_id` or use
  `..Default::default()`. Existing JSON jobs can omit the field.
- Optional `book_id` on `input_supplied` (and the `overrides` layer) for
  `--job` runs: the caller's canonical AudiobookDB book id, used as-is and
  never catalog-authenticated, populates the `{book_id}` token in supplied
  mode; a blank value is treated as absent. In provider mode the
  catalog-resolved id stays authoritative and a conflicting override is
  ignored. `schema_version` stays 1 and `resolver_version` stays 1.
- `--job-preview`: a non-mutating preview for `--job` runs that prints the
  exact sanitized relative output path (plus the effective metadata)
  resolved by the same parsed template and resolver execution uses; it
  creates no directories, writes no media, and promises no success.
- `--machine` (job mode): stable execution results as JSON on stdout only
  (logs and progress go to stderr), enumerating every produced output and
  sidecar with per-group identity/outcome and diagnosed errors; artifact
  paths are relative to the job's `output_root` and validated inside it,
  never absolute; failure exits 1; stdout always parses.
- Engine-side no-clobber for `--job` runs: an existing final name is never
  overwritten, suffixed, or renamed; the engine publishes only via atomic
  no-replace, and a failed publication retains the recoverable stage in
  `preserved_artifacts`. See README §No-clobber for the full contract.
- No-unlink job staging: the engine never removes a media or sidecar
  staging pathname, even when a collision carries this attempt's visible
  token. Successful publication leaves staging hard links for caller-owned
  staging-tree cleanup; failed runs retain the completed media stage
  and report recoverable non-empty stages in `preserved_artifacts`.
  Staging entries are not auto-cleaned, and fresh per-attempt tokens let
  retries coexist with retained stages. Required final-sidecar removals
  remain fallible and unchanged.
- `ProcessorError` variants consolidated: a group failure now carries its
  diagnosed error and produced artifacts at the `RunOutcome`/group-outcome
  level (the machine contract) instead of the previous lossy group-failure
  variant; a pre-1.0 library API change (the documented contracts are the
  CLI and README).
- One parsed-template output-path resolver for `--job` runs (`resolver_version`
  from `--capabilities`): only template separators create directories; a
  token's value is sanitized as component data so it cannot introduce
  directories, re-substitute tokens, traverse (`..`), address a drive, or
  escape `output_root`. Unknown tokens are rejected with the token, its
  position, and the supported list. The legacy `-p`/`--path-format`
  string-replacement behavior is unchanged. New tokens: canonical `{book_id}`
  (distinct from the provider-dependent `{metadata_id}`) and singular/plural
  first-ordered `{author}`/`{narrator}`.
- `m4b-merge --capabilities`: machine-readable schema/resolver identity and
  the full token and field/cover/chapter policy vocabulary, so callers build
  pickers and validation from the engine instead of their own registry. The
  cover policy constraint now also describes the `{"write":
  "/absolute/path"}` object form the job parser accepts.
- `--job FILE` processes a book from a versioned JSON job file (schema
  `schema_version: 1`). The job is the single source of truth for the
  metadata base — an explicit catalog id via `input_provider`, or
  authoritative `input_supplied` values with no catalog lookup — the manual
  `overrides` layer, and the output (`inputs`, `output_root`,
  `path_format`, default `{author}/{title}`). It is mutually exclusive with
  the legacy `-i`/`-o`/`-p`/`-a`/`--completed-directory` flags. An
  unresolvable explicit id, a release the book does not carry, or a missing
  client fails the job before discovery, merge, or source moves. The
  provider cover URL (when present) is embedded, and the resolved chapters
  are embedded with a `chapters.txt` sidecar.
- Independent cover and chapter write policies on the `--job` input.
  Cover: `write_url` (default; the provider cover URL when present), `{"write":
  "/absolute/path"}` (local file inside the job's `output_root`; paths that
  escape the asset area, including via a symlink, are rejected before any
  read, and the read is bounded to 5 MiB), `{"write_url": "https://…"}`,
  `preserve` (a single natively-copyable input file only), or `clear`.
  Chapters: `write` (default; explicit list
  with integer-millisecond times, or the resolved chapters, plus the
  `chapters.txt` sidecar; an explicit empty list clears, while a list that
  resolved to nothing leaves the source chapters untouched — clearing is a
  deliberate policy, never the result of an empty resolve), `preserve`
  (a single natively-copyable input file only; the source sidecar
  is carried when present, and a stale sidecar at the output path is removed
  when the source has none), or `clear`. Both
  policies reject `preserve` on a multi-file group; a strict preservation
  promise is only possible with a single natively-copyable input file. A
  cover `clear` removes the merged
  artwork, and a sidecar write failure fails the group before the sources
  move.
- Per-field metadata write policies on the `--job` input: `preserve`
  (default), `write`, and `clear` for title, subtitle, authors, narrators,
  series, description, genres, and year. Title and subtitle are independent
  components of the shared `©nam`/`©alb` pair: writing one preserves the
  other, and clearing one removes only that component — clearing the title
  leaves the subtitle as the sole surviving component: it is written alone to
  `©nam`, and `©alb` is removed because no base title survives. A preserved
  title or subtitle that cannot be established from the file's existing atoms
  fails before any atom is mutated; preserving both title and subtitle leaves
  the pair untouched, and a written title resolves a decorated album through
  its undecorated base. A `write` without a non-blank effective value is
  rejected.
  `preserve` fields keep the file's existing values even when the effective
  metadata lacks them, so an omitted policy is never an implicit clear.
- Chapter embedding into M4B files using native mp4ameta library
- Chapters are now embedded directly into the M4B container, not just written to chapters.txt
- Full chapter metadata round-trip: extraction from source → embedding in output
- New **AudiobookDB** metadata source (`https://audiobookdb.org`, v1.0.0 API contract),
  selected by default via `--metadata-source audiobookdb`:
  - ASIN resolution via `GET /audiobooks/external/audible/{ASIN}`, with an
    internal-ID retry when the ASIN endpoint 404s
  - Cover art from the documented full-resolution `sourceUrl` (768px `large.jpg` fallback)
  - Series positions from the authoritative `position` object
  - Retry logic honors the `Retry-After` header on 429s

### Fixed
- `--job` runs now publish output on filesystems that cannot create hard
  links — for example an Unraid user share, where the FUSE `shfs` driver
  answers the kernel's link request with `ENOSYS` and the kernel reports
  `EPERM`. A refused no-replace link now falls back to creating the final
  name with `O_EXCL` and copying the reserved staging inode into it, for
  the media and for its sidecars. Publication stays no-clobber on both
  paths: an existing final name is still a diagnosed collision. A copy that
  fails after it created the final name reports that partial entry in the
  machine result as `incomplete_artifacts` and retains the complete stage;
  a failed sidecar now reports its retained stage too. Both entries are
  validated against the descriptor this run holds, so a replaced entry,
  symlink, or empty stage is not reported.
- Local cover embedding from a `--job` cover `write` path now works on
  Linux kernels without `openat2` (pre-5.6, for example Synology DSM 7 on
  kernel 4.4): when the syscall is unavailable or a seccomp profile refuses
  it, the root-relative open falls back to a per-component
  `openat(O_NOFOLLOW)` walk. The walk keeps the `RESOLVE_BENEATH |
  RESOLVE_NO_SYMLINKS` refusals, resolves `..` through the kernel so its
  search-permission check applies, pins the final entry with `O_PATH`, and
  checks its location through `/proc/self/fd` before opening it for
  reading. The compatibility walk reopens the verified descriptor through
  `/proc/self/fd`, so it requires an accessible procfs; a chroot or
  container that hides or masks it fails with a diagnostic that says so.
  The `openat2` path returns its readable descriptor directly. The walk
  fails closed unless every directory whose entries it resolves is owned
  by the effective user or root and writable only by them: a directory
  renamed out of the root and restored before that check is not detected,
  so another principal must not be able to rename the tree. Ancestors
  above the asset root are not checked because the root is pinned by
  descriptor. `openat2` remains the first choice.
- A job `path_format` segment that exists only for empty tokens no longer
  becomes a path component: if every token in a segment resolves empty, the
  literal text around them leaves no segment, so `({metadata_id})` in supplied
  mode writes no `()` directory. Literal text in a segment that another token
  fills stays, and a segment with no tokens is unchanged. This is a
  substitution-rule change, so `resolver_version` moves to `"3"`;
  `schema_version` stays 1 and the legacy `-p`/`--path-format` path is
  unchanged.
- A `--job` that writes the title while preserving the subtitle no longer
  fails on files whose `©alb` is a decorated form of the title, for example
  `"Title (Unabridged)"` or a series-bracketed album. The decorated-base
  recovery runs when the title is written. A recognized leading
  series bracket (`"[Series 02] - Title"`) or trailing parenthetical
  qualifier is stripped, and the undecorated base decides: an exact `©nam`
  match means no subtitle, and a `base - subtitle` `©nam` keeps the subtitle.
  An album with no `©nam` carries no subtitle to keep. A pair that remains
  ambiguous, and title `clear` plus subtitle `preserve` over an inconsistent
  pair, still fail before mutation; preserving both components leaves the
  atoms untouched.
- Chapterless input groups (split MP3/M4A without embedded chapters and without provider chapters) now get one generated chapter per input track, titled `Chapter 01`, `Chapter 02`, … and embedded in the merged M4B, matching the pre-rewrite `ChaptersFromFileTracks` behaviour. Chapters and the `chapters.txt` sidecar are written even when no provider metadata was available.
- Audnexus lookups now fetch chapter markers from `/books/{asin}/chapters` (the book endpoint never returns them), honor `isAccurate`, and carry the configured region on both requests.
- Chapter embedding now writes the QuickTime chapter track (`chap` reference) alongside the Nero `chpl` list via mp4ameta, so Apple/AVFoundation players see chapter markers.
- Release assets are uploaded with their plain file names (`m4b-merge-linux`,
  `m4b-merge-linux-arm64`, `m4b-merge-macos`, `m4b-merge-windows.exe`). New
  uploads no longer attach a `m4b-publish-v1;…` display label, which the
  GitHub web UI rendered as the asset name and made the release page show
  long, unreadable names. The v2.0.0 and v2.0.1 assets had their provenance
  labels cleared by a one-time manual API cleanup, so they are now
  reconciled by content digest like any unlabeled asset; no code path
  re-uploads or relabels them.
- Release titles are the bare version (`vX.Y.Z`) instead of `Release vX.Y.Z`.
- A failed publication copy now retains the partial file at the
  destination name instead of unlinking it. This keeps the no-clobber
  contract: a name replaced concurrently after the identity check is
  never removed, even when the copy itself failed partway. The retained
  partial is not reported in `preserved_artifacts`. Because it occupies
  the destination name, a retry fails with `OutputCollision` until the
  caller removes it.

### Changed
- `--job` output paths: a `path_format` that resolves to no components (for
  example `{subtitle}` on a book with no subtitle) now fails the group with an
  `EmptyPath` error before any file is touched, instead of the legacy
  `output.m4b` fallback; the legacy `-p`/`--path-format` path is unchanged.
- **Breaking (Linux):** release Linux assets are now static-musl binaries.
  From the release following v2.0.0, `m4b-merge-linux` is x86-64 static
  musl and `m4b-merge-linux-arm64` is ARM64 static musl; no GNU-linked
  Linux asset is produced. For v2.0.0 specifically, `m4b-merge-linux`
  remains the original GNU binary and the assets added to that release
  are the x86-64 `m4b-merge-linux-musl` and the ARM64
  `m4b-merge-linux-arm64`. Select release assets by exact full name.
- Linux release assets are now the exact bytes extracted from the
  digest-pinned GHCR image, stripped once in the builder and proven
  natively before publication; the GNU-vs-musl parity benchmark posts
  its per-case report as evidence — measurement noise and inconclusive
  bounds are advisory, but a functional merge/probe failure fails the
  job and blocks the tag, and on that path the report is never written.
- Release pipeline: ordinary work lands on `develop` and is promoted to `main` as a frozen tree; versions are no longer prepared on `develop` — instead the `Release` workflow reserves the `vX.Y.Z` tag for the frozen `main` SHA at release time (`scripts/release.py reserve`) and publishes the tested SHA, with no Cargo version commits, source edits, merge-back, or `latest` writes. release-please configuration and manifest removed.
- Release helper finalizes drafts from the authenticated, paginated release listing (exact `tag_name` match; duplicate records fail closed; listing failures propagate without creating releases) and publishes with `--latest` computed from published non-prerelease semver releases, so a delayed lower release never rolls back the GitHub *Latest* label.
- **Breaking:** `--asin` renamed to `--metadata-id` (accepts an ASIN or an AudiobookDB
  book ID); new `--metadata-source` flag
  (default `audiobookdb`) selects the metadata source, and new `--api-url` overrides the
  selected source's default API URL. `--api-url` no longer implies the Audnexus
  source: it only overrides the URL for the source chosen by `--metadata-source`,
  and m4b-merge warns when a URL is passed to the AudiobookDB client.
- **Deliberate behavior change:** looked-up editions are now release-first. The
  selected release's title, subtitle, and release date win when present, with the
  book-level title/subtitle as fallback (year falls back to the book copyright,
  then original publication; subtitle to the book subtitle, then its
  disambiguation). This applies to the legacy `--metadata-id` CLI path as well as
  the `--job` `input_provider` path, so reissued editions now embed the release
  title and `©day` where they previously embedded the book title and copyright
  year. A pinned `release_id` the book does not carry fails with a diagnosed
  error rather than silently falling back to the book's first release.

## [1.0.1](https://github.com/djdembeck/m4b-merge/compare/v1.0.0...v1.0.1) (2026-08-03)

### Bug Fixes

* **audio:** eliminate TOCTOU in concat file list creation ([8afebaa](https://github.com/djdembeck/m4b-merge/commit/8afebaa6158552c50ee889d59e000e60594e947f))
* **ffmpeg:** remove dead prepare_concat_file_list, canonicalize concat paths ([#423](https://github.com/djdembeck/m4b-merge/issues/423)) ([b148e39](https://github.com/djdembeck/m4b-merge/commit/b148e39ef6a86610945059b6692ae481eeb4a85d))
* use absolute paths for concat file list ([#419](https://github.com/djdembeck/m4b-merge/issues/419)) ([8858d6a](https://github.com/djdembeck/m4b-merge/commit/8858d6a3364a3c4276b02ed0d40fa162a8d0915e))

## [1.0.0](https://github.com/djdembeck/m4b-merge/compare/v1.0.0...v1.0.0) (2026-07-20)


### Features

* **ci:** add workflow_dispatch to release workflow ([83ade7b](https://github.com/djdembeck/m4b-merge/commit/83ade7ba76d80f0d4bbe923f355f7ae25a5d28b1))


### Bug Fixes

* **ci:** pass full image refs to docker manifest assembly ([4b833b7](https://github.com/djdembeck/m4b-merge/commit/4b833b71d8d11b362734ccd67470a1cfadafff1c))
* **docker:** disable auto-generated latest tag and skip tagless refs ([d68f93d](https://github.com/djdembeck/m4b-merge/commit/d68f93d97a280fe29702a4f7bb3bac3abbfabeb4))
* **docker:** disable latest tag in manifest job metadata ([29ee9ee](https://github.com/djdembeck/m4b-merge/commit/29ee9ee13d9073c4d8b5394d06ea2df480f7bdbd))
* **docker:** point latest tag at multi-arch manifest ([8880992](https://github.com/djdembeck/m4b-merge/commit/888099289ae5995c4749ba3f4b587ee6ee1947e3))

### [0.5.3](https://github.com/djdembeck/m4b-merge/compare/v0.5.2...v0.5.3) (2024-08-07)

### Bug Fixes

  * If junk_dir is not set, do not perform post-process move ([4286a1c](https://github.com/djdembeck/m4b-merge/commit/4286a1ce7c50d56d5d9e22136cbdc292cd3d52e3))
  * Add --tmp-dir with os.pid to each m4b-tool invocation ([36689e8](https://github.com/djdembeck/m4b-merge/commit/36689e8f52ed7af7e3c70660501529d852dc482e))


### [0.5.2](https://github.com/djdembeck/m4b-merge/compare/v0.5.1...v0.5.2) (2023-04-27)


### Bug Fixes

* file_title not found, replaced with title ([3ec4d66](https://github.com/djdembeck/m4b-merge/commit/3ec4d661fd032836b374e277d2b947a170d16716))

### [0.5.1](https://github.com/djdembeck/m4b-merge/compare/v0.5.0...v0.5.1) (2023-02-24)


### Bug Fixes

* **merge:** :bug: incorrect dict key ([54d4a8b](https://github.com/djdembeck/m4b-merge/commit/54d4a8b259a0486ace02f69264aeacd7e224f26f))

## [0.5.0](https://github.com/djdembeck/m4b-merge/compare/v0.4.11...v0.5.0) (2023-02-24)


### Features

* **merge:** :sparkles: add support for `asin` as output path term ([87a3623](https://github.com/djdembeck/m4b-merge/commit/87a3623fd9799d5c7f30da34015b84b17eadb12d))

### [0.4.11](https://github.com/djdembeck/m4b-merge/compare/v0.4.10...v0.4.11) (2023-01-23)


### Bug Fixes

* write temporary covers to `input_path` ([#104](https://github.com/djdembeck/m4b-merge/issues/104)) ([7cfca92](https://github.com/djdembeck/m4b-merge/commit/7cfca92b61ad8f47a656418fb8385acc6625b0d9)), closes [#103](https://github.com/djdembeck/m4b-merge/issues/103)

### [0.4.10](https://github.com/djdembeck/m4b-merge/compare/v0.4.8...v0.4.10) (2022-09-21)


### Bug Fixes

* **merge:** :bug: properly fix moving completed input files ([f0f4ae9](https://github.com/djdembeck/m4b-merge/commit/f0f4ae9468796f13d6738cb4ba9592df9e858d74))

### [0.4.8](https://github.com/djdembeck/m4b-merge/compare/v0.4.7...v0.4.8) (2022-09-12)


### Features

* **merge:** :sparkles: use LOG_LEVEL from environment variable if available ([6779104](https://github.com/djdembeck/m4b-merge/commit/677910471c1ea88f272df29d1b5f0faf34e6b073))


### Bug Fixes

* **merge:** :ambulance: fix crash on single file in a folder ([a895b4d](https://github.com/djdembeck/m4b-merge/commit/a895b4de44f549068c4b010a3b4fb1a82d1750ad))
* **merge:** :bug: handle case where input has no `bit_rate` and/or `sample_rate` ([9e17fbd](https://github.com/djdembeck/m4b-merge/commit/9e17fbd7b58145461ca1cee422ab881e76415483))

### [0.4.7](https://github.com/djdembeck/m4b-merge/compare/v0.4.6...v0.4.7) (2022-02-28)


### Bug Fixes

* **docker:** :ambulance: also chown /config ([8e99393](https://github.com/djdembeck/m4b-merge/commit/8e993935e92cd2e49a10cd2abbec4cf394bbee83))
* **docker:** :bug: better startup permissions management ([3c4cef5](https://github.com/djdembeck/m4b-merge/commit/3c4cef567f185e2c690c043b2316c1e4439ed441))
* **merge:** :bug: cleanup find_extension process ([a37bfbe](https://github.com/djdembeck/m4b-merge/commit/a37bfbe96870774d35e3255813932f7ce2e7c518))
* **merge:** :bug: separate these into own functions so multi disc and single file both can pick up unknown extensions ([a8da6b5](https://github.com/djdembeck/m4b-merge/commit/a8da6b5ab3fe726057d4c9b18a7d486f5947990a))

### [0.4.6](https://github.com/djdembeck/m4b-merge/compare/v0.4.5...v0.4.6) (2022-02-07)

### [0.4.2](https://github.com/djdembeck/m4b-merge/compare/v0.4.1...v0.4.2) (2021-11-04)

### [0.4.5](https://github.com/djdembeck/m4b-merge/compare/v0.4.4...v0.4.5) (2021-12-06)


### Bug Fixes

* **merge:** :bug: handle api having no author or narrators ([3adac9b](https://github.com/djdembeck/m4b-merge/commit/3adac9bd66480e1b373f9a17946dbd6c355f1e9e))

### [0.4.4](https://github.com/djdembeck/m4b-merge/compare/v0.4.3...v0.4.4) (2021-11-26)


### Features

* **merge:** :sparkles: Allow specifying output naming convention ([8980308](https://github.com/djdembeck/m4b-merge/commit/89803080db9816b8a71b8ff2d1f5135c2199c4dc))


### Bug Fixes

* **merge:** :bug: don't create empty directory of file name ([cbd2297](https://github.com/djdembeck/m4b-merge/commit/cbd22973d137875a317d68dd444897f44ecb0830))
* **merge:** :bug: fix replace_tag replacing partial terms instead of full term ([7abea6f](https://github.com/djdembeck/m4b-merge/commit/7abea6fd5c08252e4413f42b83ca1ecff5a28479))

### [0.4.3](https://github.com/djdembeck/m4b-merge/compare/v0.4.1...v0.4.3) (2021-11-18)


### Features

* **merge:** :construction: better config 1: move user configurable options to arguments ([c2cd229](https://github.com/djdembeck/m4b-merge/commit/c2cd2292fc8d3b3d50511deaf404e3df487cfb86))


### Bug Fixes

* **audible:** :bug: fix double import config issue with api_url ([0e657fb](https://github.com/djdembeck/m4b-merge/commit/0e657fb0ae2a0a7d58dd53d72110d66e75dfef3b))
* **audible:** :bug: fix validate url ([36a357b](https://github.com/djdembeck/m4b-merge/commit/36a357bbfd030165c09a45e33baae17ee8c20d94))
* **audible:** :bug: pass url directly instead of importing config ([27f796f](https://github.com/djdembeck/m4b-merge/commit/27f796fb01f4d20bf9a12eafe7eb7fc5ff8430d6))
* **merge:** :ambulance: fix  inconsistent variable name ([51b9b94](https://github.com/djdembeck/m4b-merge/commit/51b9b94d1b96d073587a2cf760565cff479ab049))
* **merge:** :bug: fix asin validation before merge ([0d00c09](https://github.com/djdembeck/m4b-merge/commit/0d00c09d07322a34bd18d560e15bac333090bc67))
* **merge:** :bug: fix error when no cover exists ([b42b081](https://github.com/djdembeck/m4b-merge/commit/b42b081bdf28f4c526fedd8bd71870d8252481ea))
* **merge:** :bug: fix path comparison for junk dir ([a98c828](https://github.com/djdembeck/m4b-merge/commit/a98c8287069fbf90a075826848e2433225046992))

### [0.4.2](https://github.com/djdembeck/m4b-merge/compare/v0.4.1...v0.4.2) (2021-11-03)


### Bug Fixes

* **merge:** :bug: fix error when no cover exists ([b42b081](https://github.com/djdembeck/m4b-merge/commit/b42b081bdf28f4c526fedd8bd71870d8252481ea))

### [0.4.1](https://github.com/djdembeck/m4b-merge/compare/v0.3.5...v0.4.1) (2021-10-06)


### Bug Fixes

* **audible:** :bug: verify isAccurate exists before using it ([6f21eae](https://github.com/djdembeck/m4b-merge/commit/6f21eae6c343e14aafb1a4521444b1ad687c8184))
* **merge:** :bug: don't expect series position to exist ([cf41203](https://github.com/djdembeck/m4b-merge/commit/cf412030db3b9d2c67632f6ea1737c478bb3ad20))
* **merge:** :bug: set series_position to none if it doesn't exist ([3aaed08](https://github.com/djdembeck/m4b-merge/commit/3aaed08889f9585ad6b96a4a2f3434f7f0144f00))
