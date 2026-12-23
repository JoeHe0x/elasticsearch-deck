# Research Log

Research, survey and verification notes, started during the M0 prototype. Only record what was actually checked.

## Schema source: elasticsearch-specification

Checked 2026-11-12 against `output/schema/schema.json` on `main` (11.5 MB, Apache-2.0).

- Version branches `7.17`, `8.15`, `8.19`, `9.0` each ship their own `output/schema/schema.json`
  (HTTP 200 on raw URL; contents of the older branches were not inspected).
  Per-version packaging can therefore pick a branch instead of filtering by `since`.
- Top level: `endpoints` (617) and `types` (4042). Type kinds: `interface`, `request`, `response`, `enum`, `type_alias`.
- Endpoint: `urls[]` with `path` templates (`/{index}/_search`) and `methods[]`; `request` points at a `request` type.
- Request type: `body.kind == "properties"` holds body properties; `path` and `query` hold URL parameters.
- Property: `name`, `required`, `type`, optional `aliases` (e.g. `aggs`), `deprecation`, `availability`.
  Only 335 of 11624 properties carry `availability`; 275 have `stack.since`. Most properties have no version info,
  so branch-per-version packaging is needed for filtering to be reliable.
- Value types: `instance_of`, `array_of`, `dictionary_of` (user-defined keys), `union_of`, `literal_value`, `user_defined_value`.
- Query DSL variants: `_types.query_dsl.QueryContainer` is an `interface` with `variants.kind == "container"`
  and one property per query type (63 on `main`). `_search` body `query` points at it, so the M0
  "keywords under `query`" completion can come straight from this type.
- Other variant kinds exist on type aliases (e.g. `internal_tag`); not yet surveyed.

Not verified: how `inherits`/`attachedBehaviors` must be merged into a request's properties, and how
`aggregations` containers (`dictionary_of` + variants) should drive completion.

## Prior-art survey (library-first)

Checked 2026-11-12 via crates.io API, `gh api`, and the published `gpui-component` / `gpui-base` 0.9.1 sources. The APIs cited
below were re-checked against 0.10.0 on 2026-11-19 (see "GPUI Kit 0.10.0 upgrade" at the end).

| Need | Candidate | Finding | Decision |
|---|---|---|---|
| Schema source | `elasticsearch-specification` (Apache-2.0) | Official, versioned per branch, see above | Use |
| Completion data format | Kibana Console `generated/*.json` (613 files, from the spec) | Kibana is AGPLv3 / SSPL / ELv2 (repo `LICENSE.txt`), not compatible with an MIT/Apache project | **Do not vendor or port code.** Design reference only; generate our own index from the spec |
| Rust crate for the ES spec / DSL completion | none found on crates.io | `elasticsearch-dsl` (0.4.26) is a typed query *builder*, not a completion source | Nothing reusable |
| Editor completion UI | `gpui-component` `input` editor | Ships an LSP-shaped `CompletionProvider` trait (`gpui-base` `input/editor/lsp/completions.rs`): `completions(&Rope, byte offset, CompletionContext, ..) -> Task<Result<CompletionResponse>>`, using `lsp-types` 0.97 | Use. Do not build our own popup |
| LSP types | `lsp-types` 0.97 (MIT) | Same crate and version `gpui-base` uses, so completion items can pass through without conversion | Use |
| LSP server framework | `lsp-server` 0.10 (MIT/Apache, rust-analyzer, sync, stdio) | Depends only on `serde_json`, so it pairs with `lsp-types` 0.97 | Preferred for `es-dsl-lsp` |
| | `tower-lsp-server` 0.23 / 0.24-rc | Uses `ls-types` / `gen-lsp-types`, not `lsp-types` 0.97, so types would need conversion | Rejected for now |
| | `async-lsp` 0.2.4 | Pinned to `lsp-types` ^0.95, mismatch with 0.97 | Rejected for now |
| Tolerant JSON parsing | `tree-sitter-json` 0.24 (error-tolerant, incremental) | Tried, see "tree-sitter-json experiment" below: unusable for truncated prefixes | Rejected for cursor-path extraction; keep `cursor_at` |
| | `jsonc-parser` 0.34 | Aimed at valid JSONC; recovery on truncated input not checked | Not evaluated further |

Implications:

- The editor-to-completion seam already exists: `es-deck` only needs a `CompletionProvider` that talks to the LSP, so
  the UI-side completion code should be thin (constraint 3 in CLAUDE.md still holds).
- `es-dsl-lsp` can be `lsp-server` + `lsp-types`; whether the in-app path runs the server in-process or over stdio is undecided.
- `es-dsl-core::cursor_at` stays hand-written: the tree-sitter comparison below found no usable alternative.
- Not verified: `CompletionProvider` behavior with IME and its popup positioning (that is M0 item 1).

## tree-sitter-json experiment

Checked 2026-11-12 with a throwaway crate (outside the repo) using `tree-sitter` 0.27 + `tree-sitter-json` 0.24.8,
comparing against `cursor_at` on 143 inputs (14 hand-written cases plus every prefix of a realistic `_search` body).

- Result: the parse trees of truncated input carry no nesting. Examples (S-expressions):
  - `{"query": {"bo` -> `(ERROR (string (string_content)) (string_content))`
  - `{"query":{"bool":{"must":[{},{` -> `(ERROR (string ..) (string ..) (string ..) (object))`
  - `{"a":"abc` -> `(ERROR (string (string_content)) (string_content))`
  Unclosed `{`, `[` and `:` produce no nodes, so path and key/value slot cannot be read from the tree.
  A `pair` node only appears once the value is complete (`{"a":1,` -> `(document (ERROR (pair ..)))`).
- Recovering the structure would mean re-scanning tokens and matching brackets, which is what `cursor_at` already does.
- Not tested: input with text after the cursor (mid-document edits), where tree-sitter should do better.
  Completion in M0 only needs the prefix, so this does not change the decision. Revisit for diagnostics/hover,
  which run on complete documents.

## Schema-driven key completion (survey and first result)

Checked 2026-11-12 on crates.io and GitHub.

- Search terms: "json schema completion", "json language server", "json schema lsp completion", "jsonc path cursor",
  "elasticsearch query dsl" (crates.io); "elasticsearch query dsl autocomplete language-server" and
  "json schema language server rust completion" (GitHub, no results).
- No crate does schema-driven completion for a JSON document. `elasticsearch-dsl` 0.4 is a typed query builder, not a completion source;
  the LSP-related crates found are unrelated runtimes or language-specific servers.
- Kibana's console definitions stay off limits (licence), see the survey table above.
- Decision: hand-write the descent in `es-dsl-core::complete` (about 100 lines on top of `cursor_at` and the index). It reuses the spec index instead of a keyword table.

Result on the real `main` index (release build, one call each, wall time on this machine, not a benchmark):

- `{"query": {"bo` -> `bool`, `boosting`; `{"query": {"bool": {"must": [{"ma` -> 6 `match*` keys; `match.<field>` -> 13 `MatchQuery` keys. Each call took tens of microseconds.
- `{"aggs": {"x": {` -> `UnknownPath`: spec aliases (`aggs` for `aggregations`) are not in the index yet.
- Only key completion exists; value completion, enums, `inherits` and per-version filtering do not.

Update (same day): `es-deck-schema` now merges `inherits` (child hides parent, cycle-guarded) and expands `aliases` into extra keys.
On the real index (1.0 MB, up from 0.8 MB): `term.<field>` gives `_name`, `boost`, `case_insensitive`, `value` (`boost`/`_name` come from `QueryBase`);
`{"aggs": {"x": {` gives 85 aggregation keys including `aggs`; `te` there gives `terms`.
Still ignored: `behaviors` (`AdditionalProperty`/`AdditionalProperties` field-name keys, as in `terms.<field>`), generics on `inherits`.
Of 617 request types, 615 inherit an interface; only their own body properties are indexed (not checked whether any parent adds body keys).

## es-dsl-lsp (first cut)

`lsp-server` 0.10 + `lsp-types` 0.97, as chosen in the survey; nothing else hand-written for the protocol layer.

- Scope: `initialize`, full-text sync (`didOpen` / `didChange` / `didClose`), `textDocument/completion`, `shutdown` / `exit`.
  Trigger character `"`. Completion items are plain keys (`CompletionItemKind::PROPERTY`), no text edits.
- Empty results are explained with `window/logMessage` (`ValueSlot`, `UnknownPath`, ...), since LSP has no field for it.
- API facts checked in the 0.10 source: `Response` carries `response_result: Result<Value, ResponseError>` (not `result` / `error`);
  `Connection::memory()` allows an in-process end-to-end test.
- `lsp_types::Uri` has interior mutability (clippy `mutable_key_type`), so open documents are keyed by the URI string.
- Verified: unit and in-memory end-to-end tests; the release binary over real stdio with the real 1 MB index
  (`ma` inside `bool.must[{` gives 6 `match*` keys; exit code 0 after `shutdown` + `exit`).
- Not verified: any real editor client, the gpui `CompletionProvider` path, IME (M0 item 1), UTF-16 columns against a real client.
- The `es-dsl-lsp` binary needs the index path as its first argument; no bundling or version selection yet.

Request-line completion (added while the GPUI build ran): on a request line `complete` now offers methods (`PO` -> `POST`) and the next literal path segment
from the endpoint URL templates (`GET /_cat/he` -> `health`; `POST /my-index/_sea` -> `_search`, `_search_shards`, `_searchable_snapshots`).
Placeholder segments such as `{index}` are skipped (no mapping/index names yet) and query-string parameters are not indexed.
This replaces the misleading `ValueSlot` previously returned on a request line.

## GPUI CompletionProvider wiring (editor -> LSP -> popup)

- `es-deck` runs `es-dsl-lsp::serve` in-process over `Connection::memory()` (`lsp_client.rs`); `LspCompletion` (`completion.rs`) implements GPUI Kit's `CompletionProvider` and calls it from `cx.background_spawn`, so the UI thread never blocks.
- Headless test `console::tests::typing_a_key_prefix_completes_through_the_lsp` (`gpui_kit::test`, `test-support` feature): typing `q` after `{\n  "` opens the `completion-menu`; Enter yields `query` with no duplicated quote, even though items carry no `textEdit`.
- Not verified: IME / preedit, popup positioning on a real display, Windows and macOS builds.

## Dependency pitfalls hit

- `gpui-kit` pulls `gpui-fast` with `taffy =0.15.0`; an old lockfile pinned 0.15.1 and `cargo update --precise` failed. Regenerating `Cargo.lock` fixed it.
- Do not add `ropey` 1.x: gpui-base uses ropey 2.0.0-beta.1. Use `gpui_kit::component::Rope`.
- A stale cargo index cache hid `proptest 1.12`; deleting its cache entry fixed it.
- Linking the test binary needs `libxkbcommon-x11`, `libxcb-xkb` and `libx11-xcb` dev packages. Without sudo: `apt download` the `-dev` and runtime debs, `dpkg -x` them to a private dir, and set `LIBRARY_PATH` (build) and `LD_LIBRARY_PATH` (run) to its `usr/lib/x86_64-linux-gnu`. This avoids a full rebuild, unlike `RUSTFLAGS`.

## Version filtering (`availability.stack.since`)

- The spec only carries `since` (plus stability and visibility); it records no removals, so a key that was dropped in a later version still shows on newer clusters. 462 of 617 endpoints and 251 properties in the index have a `since`.
- `Prop` and `Endpoint` gained `since: Option<[u32; 3]>`. `complete(.., version)` hides anything newer than the cluster, and an unknown version hides nothing. `es-dsl-lsp <index.json> [version]` and `es-deck <index.json> [version]` take the version as an argument until connections exist.
- Real index, `POST i/_search` body keys: 36 unfiltered, 33 on 7.0 (`knn`, `rank`, `retriever` hidden), 35 on 8.11.
- Not done: `serverless` availability, `stability` (experimental/beta) and `visibility: private` are ignored; `featureFlag` is ignored.

## Query-string parameter completion

- `Endpoint.query` holds the request's `query` properties plus those of its `attachedBehaviors` (`_spec_utils.CommonQueryParameters`: `pretty`, `human`, `error_trace`, `filter_path`); 615 of 617 requests attach it. Only names are indexed; value completion is not done.
- `POST idx/_search?pre|` offers `preference`, `pretty`; names already in the query string are skipped, `name=|` reports `ValueSlot`, and version filtering applies.
- Not done: path placeholders (`{index}` names) and `AdditionalProperty` behaviors.

## es-client HTTP stack survey

Needs: arbitrary method, path and raw body (console semantics); Basic and API Key auth; TLS incl. custom CA; timeouts; cancelling an in-flight request. `es-client` must not depend on UI crates.

| Candidate | License | Status (crates.io) | Verdict |
|---|---|---|---|
| `elasticsearch` (official) | Apache-2.0 | No stable release; latest is `8.19.0-alpha.1` / `9.1.0-alpha.1` (2025-08). Typed API on top of `reqwest` + `tokio` | Rejected: alpha only, and the console sends raw requests, so the typed API adds nothing |
| GPUI `http_client` | Apache-2.0 | Only a trait in this snapshot, with no TLS client; it is a UI-stack crate | Rejected: violates the dependency direction |
| `ureq` 3.5 | MIT/Apache-2.0 | Active (2026-11), sync, no tokio | Rejected: an in-flight request cannot be cancelled, only abandoned |
| `isahc` 2.0 | MIT | Small user base, libcurl based | Rejected: system library dependency |
| `reqwest` 0.13.5 | MIT/Apache-2.0 | Active (2026-09), ~263M recent downloads, tokio based | **Chosen**: dropping the future (or `JoinHandle::abort`) cancels the request |

Choice: `reqwest` with `default-features = false, features = ["rustls"]`. Probe in a scratch crate: resolves to 123 crates, `cargo build` took 27 s on this Linux box. It uses `aws-lc-rs` as the crypto provider and `rustls-platform-verifier` (the OS trust store). `tokio` and `hyper` are already in `Cargo.lock` through GPUI.

Integration plan: `es-client` owns a small tokio runtime and exposes async calls; `es-deck` awaits the `JoinHandle` inside `cx.background_spawn`, and aborting the handle cancels the request.

Test doubles: `httpmock` 0.9 (MIT, active 2026-10) as a dev-dependency; real-cluster tests stay behind `it-cluster`.

Later, credentials: `keyring` 4.2 (MIT/Apache-2.0). Not probed: it needs a Secret Service (D-Bus) on Linux.

Unverified: `aws-lc-sys` on Windows and macOS (it may need a C toolchain or NASM there); `ring` through `rustls-no-provider` is the fallback.

## Reference: decompiled commercial JetBrains plugin (design reference only)

Checked 2026-11-16 by reading `C:\Code\elasticsearch4idea-vineflower-sources` (decompiled, obfuscated, commercial). Licence: do not copy code or data tables; used only to see what a finished product covers.

- It hand-writes its API tables (`EsRestApiCatalog`, `SearchApiSpecs`, `QueryDslSpecs`, ... 1000+ lines each) and special-cases bodies by request kind (search, reindex, create-index mapping, bulk). We keep generating from the spec instead.
- Capabilities worth matching, mapped to PRD items: index-name completion from the cluster (A5), field completion from live mapping with a same-nested-path filter (A4), snippet-style insertion of whole clauses (A3), documentation popups (A8), JSON duplicate-key and syntax inspections (A9), bulk bodies parsed as alternating action/source lines (E4).

## Value completion (first slice of "complete" coverage)

- `Index.enums` (spec `enum` members) plus `TypeRef::Bool` / `TypeRef::Literal` feed value completion. Value slot descends the same path as key completion; outside a string, string values come back quoted, inside an open string they are unquoted and prefix-filtered (`Slot::Str`).
- Table tests cover enum, bool, literal and unknown-path cases against a synthetic index. Not yet run against the real 11 MB spec, so enum coverage there is unchecked.
- Still missing for value completion: `type_alias` expansion (e.g. aliases to enums or unions), numeric ranges, unquoted-token prefixes (`tr|`), snippets for object-valued properties.

Update (same day): `es-deck-schema` expands non-generic `type_alias` inline (depth limit 8, so self-referencing aliases terminate); generic aliases stay plain names.
On the real `main` spec: index grows from 1.0 MB to 1.7 MB, 406 enums, 2186 of 12705 properties offer values, including `_search` body `explain`, `track_total_hits`, `profile`, `_source`, `track_scores`, `version`, `seq_no_primary_term`, `search_after`.
Not checked: whether every one of those values is sensible (e.g. `search_after` offering a literal), and `sort` (its value type is a union of object forms).

## Open keys (`AdditionalProperty` / `AdditionalProperties` behaviors)

- `Index.open` maps a type to `OpenKey { is_field, value }`; `es-deck-schema` reads the behavior's generics (`K`, `V`) and inherits it from ancestors. `is_field` is true when `K` is `_types.Field`, so mapping field names can supply key candidates later.
- Descent: a key not declared on a type falls through to its open key's value type (declared keys win). So value completion works under e.g. `terms.<field>`.
- Real `main` spec: 65 types have an open key, 13 of them field-keyed (`TermsQuery`, `GeoBoundingBoxQuery`, `GeoDistanceQuery`, `GeoShapeQuery`, decay functions, ...).
- Not done: key candidates for open keys (need mapping, step 4), generic `V` parameters, `OverloadOf` behaviors (21 types, not surveyed).
- Not verified end to end on the real index through the LSP; only table tests on a synthetic index and the converter test.

## NDJSON and value-typed bodies

- Spec request bodies come in three kinds: `no_body` (349), `properties` (234), `value` (36). Value bodies were ignored before. Now `Endpoint.body_ty` holds a single-type body (29 endpoints on `main`, e.g. `PUT _settings` -> `IndexSettings`) and `Endpoint.lines` holds NDJSON line types (7 endpoints: `bulk`, `monitoring.bulk`, `msearch`, `msearch_template`, `fleet.msearch`, `ml.post_data`, `text_structure.find_structure`), taken from `requestMediaType: application/x-ndjson` and the element union.
- Line roles are not in the spec, so the engine uses one small rule: with 2 line types, lines alternate header/body; with 3 (bulk), a line following an action is its payload, except after `delete` (no payload line) and `index`/`create` (the payload is a user document, reported as `NoCompletion::FreeForm`); `update`'s payload is the update action. One type means every line has that type.
- The cursor line is scanned on its own, so the JSON path restarts at each line. Blank lines are skipped when counting.
- Not done: multi-line (pretty-printed) JSON inside an NDJSON body; the 29 value bodies were only checked through the converter and a synthetic table, not by hand against the real index; `OverloadOf` behaviors.

## Field-name completion from mapping (first version)

- Core: `Fields` trait (`fields(target_index) -> Vec<Field>`), `NoFields`, and `parse_mapping` for a `GET /{index}/_mapping` response (objects, nested, multi-fields, merged across indices). The engine does no I/O. `complete_with(.., &dyn Fields)` is the new entry point; `complete` keeps its signature. `es-dsl-lsp` has `serve_with(.., &dyn Fields)`; `serve` passes `NoFields`.
- Schema: `TypeRef::Field` (spec `_types.Field`, checked before alias expansion) and `TypeRef::FieldDict` (a `dictionary_of` keyed by `_types.Field`).
- Field names are offered (a) as values where a property takes a `Field`, through arrays and unions, quoted outside a string; (b) as keys under a `FieldDict` or an open key with `is_field` (`match.<field>`, `terms.<field>`), together with declared keys.
- The target index is the path segment standing for `{index}` in the matching URL template; `""` when the path has none. With no mapping for it the result is `NoCompletion::NoMapping`, not an empty list.
- Not done at this point: filtering by field type (PRD A4 asks for numeric/date only under `range`). The spec does not say which field types a clause accepts, so this needs either a rule table or per-clause metadata; left out of this version. (Implemented later from schema container names; see "Clause-aware field completion and container insertion".) Also not done: fetching mappings (`es-client` call, cache, refresh), wiring a `Fields` impl into `es-deck`, large-mapping performance (PRD 6.3), index/alias name completion (A5).
- Not verified: behavior on a real cluster mapping; only synthetic mappings in tests.

## Candidates with kind and detail

- `candidates_with` returns `Candidate { label, kind, detail }` (`Kind`: Method, Path, Param, Key, Value, Field). `complete` / `complete_with` stay as label-only wrappers so existing table tests are unchanged.
- `detail` is a one-line schema type for keys and parameters (`Query`, `Query[]`, `{field: Query}`, `boolean`, unions joined with ` | `) and the mapping type for fields (`keyword`, `text`, ...). Types the index cannot describe (`Other`) give no detail.
- `es-dsl-lsp` maps `Kind` to `CompletionItemKind` and fills `CompletionItem.detail`. Items still carry no `textEdit` or snippet at this point: object-valued keys do not insert `{}` yet, because the editor's quote handling was only verified for plain labels (see "GPUI CompletionProvider wiring"). (Container insertion was added later; see "Clause-aware field completion and container insertion".)
- Not done: snippets for object/array values, documentation text (the index holds no descriptions; hover and docs need them added at build time and will grow the index), sort priority beyond alphabetical, and the `es-deck` popup rendering of `detail` and icons (the headless UI test was not run here, see the missing `libxkbcommon-x11`).

## Completion benchmark cases and proptest

- `tests/completion_cases/*.cases` (32 cases, written from the search / query DSL / bulk / msearch / reindex / mapping reference examples): request text with a `|` cursor, `has:` labels that must be offered, `lacks:` labels that must not, `none:` for no candidates. Runner: `tests/completion_cases.rs`, wired as a test of `es-deck-schema`.
- The real `schema.json` is not committed, so the runner needs `ES_SPEC_SCHEMA=<path>`. Without it the test fails with an instruction instead of reporting success, so a plain `cargo test` cannot be green while these cases never ran.
- Result on the 8.x spec, version 8.15.0: 32/32 pass after one case was adjusted. That case was an empty editor expecting method names. The engine deliberately offers none for an empty request-line prefix, so the case now types `P|`.
- The runner also completes at every prefix of every case on the real index (no panic).
- `es-dsl-core` has a proptest (`never_panics_on_random_text`) over random request/JSON fragments with the cursor anywhere, including past the end of the text and inside a multi-byte character.
- Not measured: Top-5 hit rate (G1) over a representative sample. 32 hand-picked cases are a smoke set, not a rate. Mapping fields in the runner are a fixed stub, and the cases have not been cross-checked against Kibana Console output.

## Index and alias name completion (engine side only)

- `Fields::names()` (default empty) supplies index/alias names; the request-line completer offers them (`Kind::Index`, LSP `MODULE`) wherever a matching URL template has `{index}` at the cursor segment. Comma lists complete the last element.
- `parse_names(cat_indices_json, alias_json)` turns `GET _cat/indices?format=json` and `GET _alias` responses into one sorted, deduplicated list.
- Not done: nothing fetches those two calls yet (`es-client` is not wired to `es-deck`), so in the app the list is empty. The same applies to mappings. Unverified: whether the editor replaces only the last comma element or the whole word when accepting.

## Cluster metadata cache (es-client, not yet wired into the app)

- `es_client::ClusterMeta` implements `Fields`: `fields(target)` / `names()` only read a shared cache (never block); a missed target is remembered, and the async `refresh(&Client)` reloads `_cat/indices` + `_alias` and fetches `GET {target}/_mapping` for every remembered target. Only targets made of `[A-Za-z0-9-_.*,]` are fetched, so a typed path cannot add segments or query strings to the request.
- Tested against a mock server (miss → refresh → hit; unsafe target never requested). Not tested: a real cluster, large mappings and 401/403 handling beyond "keep the old data". Refresh scheduling, mapping TTL, invalidation and the wake-up are covered in "Ranking, schema documentation, value positions and LSP snippets".
- Not wired: `es-deck` has no connection config yet, and credentials may only come from the OS keychain, so nothing constructs a `Client`, calls `refresh`, or passes the cache to `serve_with`.

## Connection settings (minimal) and metadata refresh

- Research: `keyring` 4.2 (MIT OR Apache-2.0, default `v1` feature = Keychain / Credential Manager / Secret Service, `Entry::{new,set_password,get_password,delete_credential}`) for secrets; `dirs` 6 for the per-user config directory. Both are new dependencies; `keyring` pulls in the platform keychain crates (zbus on Linux).
- `es_client::connection`: `Connection { name, url, auth, user }` saved as `<config dir>/elasticsearch-deck/connections.json` with no secret; secrets (password / API key / bearer token) go to the keychain under service `elasticsearch-deck`, account = connection name. `Secrets` trait with the `Keychain` implementation. `Auth::Bearer` added (sent as `Authorization: Bearer`, redacted in `Debug`).
- `es-deck`: `ConnectPanel` above the editor: name, URL, auth kind (none / Basic / API key / Bearer), user, masked secret, Connect. An empty secret field keeps the keychain value. On success it emits `Connected`; `Console` restarts the in-process LSP with the cluster version and the `ClusterMeta`, and refreshes metadata every 2 s (names at most every 30 s; mappings for targets the completer asked for).
- Verified: compiles, clippy `-D warnings`, `es-client` unit tests (file round trip without secrets, secret requirement per auth kind, Bearer header on the wire via mock server, redaction).
- NOT verified: the panel has never been rendered or clicked (the `es-deck` binary and its headless tests do not link here: missing `libxkbcommon-x11`); the keychain was never exercised (no Secret Service in this environment); no real cluster. The old CLI index/version arguments still work as the pre-connect default.
- Not done: a list/switcher and deletion of saved connections (only the first saved connection is loaded, and Connect upserts by name); TLS options (C3), read-only mode, danger confirmation; renaming a connection leaves its old keychain entry behind; metadata is cached per process and re-read after the TTLs (names 30 s, mappings 60 s) rather than invalidated by a mapping change; a refresh failure is silent.

## Hover and diagnostics (PRD A8, A9)

Research: no crate does this for the ES Query DSL; Kibana Console has no schema-based diagnostics. Hand-written on top of the completion walk (same endpoint match, body root, `resolve`), with `serde_json` for syntax errors and the spec's own `description`, `serverDefault`, `deprecation` for hover. Nothing is a keyword table.

- Index: `Prop` gained `doc` (first paragraph, at most 240 chars), `default` (spec `serverDefault`) and `deprecated`. The index grows from 1.8 MB to 3.3 MB, because inherited properties repeat their text in every child type.
- Hover: key under the cursor shows type, description, default, since-version and deprecation; the request line shows the endpoint name, URLs and since-version.
- Diagnostics (all Warning except syntax): unknown body key, key newer than the cluster version, deprecated key, unknown query-string parameter, unknown or too-new endpoint, JSON syntax error (per document; per line for NDJSON).
- A key is flagged only when every type on its path is a closed interface in the index. Enums, user-defined values and unresolved paths are never flagged. `tests/diagnostic_cases/valid.cases` (17 real-world-shaped requests) must stay clean; `invalid.cases` (6) must warn. Both ran against the 8.x spec and pass.
- LSP: `hoverProvider`, and `publishDiagnostics` on open/change (cleared on close). The app re-checks 400 ms after the last edit.

Not done: type mismatch and missing-required diagnostics. The spec's `required` and the shorthand forms (e.g. `match: {field: "text"}`) make a naive check noisy; they need the shorthand table first. Values are not checked at all. Hover on query-string parameters and on field names is missing. Hover and diagnostics were not exercised in the real editor: the GPUI headless tests cannot link on this machine.

## Console layout and connection dialog (PRD C1)

Redone after review against `docs/gpui-kit.md`: the first cut put the whole connection form above the editor, which buried the main task. Now the console is a toolbar plus the editor. The toolbar holds one ghost button (the connected name, or `Connect…`), and the Elasticsearch version in muted text. The button opens a dialog: saved connections on the left (the selected one has the selected surface), a labelled form on the right (Name, URL, Authentication, then User or Password/API key/Token only when the auth kind needs it). `Connect` is the only primary button and closes the dialog on success; a failure stays next to the actions. `Delete…` opens an alert dialog (`Delete connection "x"?`, button `Delete connection`) because the saved secret cannot be recovered.

An environment tag (dev/test/prod) was considered and dropped on the user's decision: this is a general-purpose ES tool and the tag only ever drove a banner. It is no longer part of PRD C1, and the former S1 requirement was removed. Danger-request confirmation (S2) applies to every connection.

Not verified: none of this was rendered or clicked (`es-deck` does not link here), so spacing, dialog size and focus order are unchecked; the keychain delete was never run against a real store. Not done: no Send button or response view yet (the console cannot run a request), editing a name leaves the old keychain entry, no TLS options (C3), no readonly mode, no danger-request confirmation (S2, S3), UI strings are English only (PRD U5).

## Keychain failures across platforms (macOS path-bound entries)

Seen on 2026-12-03 while reinstalling the macOS build: replacing `/Applications/elasticsearch-deck.app` and deleting `target/release/elasticsearch-deck.app` while an instance launched from the latter was still running made the next connect fail with `invalid configuration: keychain: Platform failure: UNIX[No such file or directory]`. That text is `keyring`'s `PlatformFailure` over a Security-framework error whose OSStatus is `100002`, i.e. `100000 + ENOENT`; verified with `SecCopyErrorMessageString(100001..100013)` (`UNIX[Operation not permitted]`, `UNIX[No such file or directory]`, …). The keychain item itself was intact (`security find-generic-password -s elasticsearch-deck -a @local`), and a probe process reading the same store worked, so the store was fine.

- Cause (macOS, most likely): `keyring` 4.2 selects `apple-native-keyring-store`, which uses the legacy file keychain (`SecKeychain*`). Each item carries an ACL/trusted-application list; for an ad-hoc or unsigned binary the caller is identified by the executable path. With that path deleted, the caller cannot be resolved and the lookup returns ENOENT. A properly signed/notarized app is identified by its signing identity instead, so ordinary in-place updates do not hit this. Not reproduced under control: the conclusion rests on the deleted bundle path, the intact item and the working terminal probe.
- Windows: `keyring` 4.2 selects `windows-native-keyring-store`, i.e. `CredReadW`/`CredWriteW` in Windows Credential Manager. Credentials belong to the user; any process running as that user can read them, and there is no per-item trusted-application/path ACL. `ERROR_NOT_FOUND` maps to `NoEntry`; other Win32 errors become `PlatformFailure`. Running executables are normally locked and cannot be deleted, so this failure mode does not apply.
- Linux: `keyring` 4.2 selects `zbus-secret-service-keyring-store` (Secret Service over D-Bus). Authorization is by session and unlocked collection, not by executable path. Common failures are a session without Secret Service or a locked collection.
- Practical rules: do not delete or replace an app bundle while it is running; on macOS, launch from one stable location (the installed `.app`, not `cargo run`/`target` copies) or expect a fresh keychain grant; release builds should be signed so identity does not depend on the path.
- Code change (same date): `es_client::Error::Keychain` is now separate from `Error::Config`, so the UI no longer reports a keychain failure as "invalid configuration". A keychain failure keeps the person in the connection form, shows the reason with the secret field focused, and offers typing the secret as the recovery path; when no dialog is open (status-bar switcher, startup reconnect) the panel emits `NeedsSecret` and the console opens the Connections dialog on it. Covered by a classification test and a headless-window test of the form warning.
- Verified on macOS only. The Windows and Linux statements are read from the `keyring` 4.2 backend sources, not exercised on those platforms here.

## Sending, hits table, danger confirmation and readonly (PRD A, S2, S3)

- Ctrl/Cmd+Enter or Send runs the request block under the cursor (`es_client::Request::at`); a later key binding overrides the editor's own Ctrl/Cmd+Enter. `pretty` is appended so the server indents the JSON.
- Decision: running only the request under the cursor is enough, matching Kibana Console; "run selection" and "run all" are dropped, and PRD E2 was narrowed to match. A document with several requests is still run one request at a time by moving the cursor.
- Search responses render as a `DataTable` (`es_client::parse_hits`): `_id`, `_index`, `_score` plus the union of top-level `_source` keys. No paging, sorting or filtering yet; the user edits `from`/`size`.
- `es_dsl_core::danger` asks before `DELETE`, `_delete_by_query`, `_update_by_query`, `_close`, `_forcemerge` and a `_bulk` that contains `delete`. It applies to every connection.
- `es_dsl_core::is_write` drives the readonly switch. The spec has no read/write flag, so a short list of POST/PUT reads (`READS`) is kept by hand; anything not listed counts as a write.
- Not verified: rendering, key-binding precedence, a real cluster. The readonly switch is per session and not persisted.
- TLS (PRD C3): a connection can name an extra CA file (PEM, read at connect time in the background) and can skip certificate verification. Both are saved in `connections.json` (no secrets); the skip checkbox shows a warning while on. Not verified against a real TLS cluster; client certificates (mTLS) are not supported.
- Sidebar: a filterable list of index and alias names (`targets.rs`, GPUI Kit `List`), shown once connected and refreshed with the metadata loop. Enter or a click appends a starter `GET <name>/_search` to the editor. Indices and aliases are one flat list (`ClusterMeta::names` merges them); not verified by rendering, and the filter test cannot run on this machine (es-deck does not link here).
- History (PRD H1, H3): `history.json` next to `connections.json`, newest 200 requests, shown per connection in a searchable dialog (`History…`); picking one appends it to the editor. `Clear history` empties the current connection's entries. Requests to `_security` and `_xpack` are not recorded because their bodies carry credentials. Favorites with groups and tags (H2) are not built. Request bodies are stored as typed, so other sensitive data in a body is kept.
- Format (PRD E3, partly): `es_dsl_core::format_body` re-indents the body of the request under the cursor (Format button, Ctrl/Cmd+Shift+F). It skips bodies with comments, NDJSON and invalid JSON. Compact/minify, formatting selections and bracket matching are not built. The formatted text replaces the whole document through `replace_all` so undo works, but that resets the scroll position.
- Timeout (PRD V7): per connection, whole seconds, saved in `connections.json`; empty or invalid keeps 30 s. The in-flight Cancel button already covers cancellation.
- Theme (PRD U2): Tools offers Follow system appearance, Light and Dark, with a check mark on the current choice. The choice is saved as `appearance.json` next to `connections.json` (one of `"system"`, `"light"`, `"dark"`; an unreadable file falls back to system). In system mode an OS appearance change still applies; in Light or Dark it is ignored until the user picks System again. The kit resets the radii on every theme load, so they are re-applied after the mode. Not verified by rendering, and a real OS appearance change was not exercised; on Linux the kit notes that `window.appearance()` is the reliable source, which is what system mode uses.
- Response tree and save (PRD V1, V4): any JSON response also gets a collapsible Tree view (`es_client::json_tree`, nodes addressed by JSONPath-style paths such as `$.hits.hits[0]._id`, 20,000-node cap) with `Copy path`; a non-search JSON response opens in JSON, a search in Table. `Save…` writes the whole body, not the 2 MB the JSON view shows, through the platform's save dialog. There is no success message after saving and no tree search. Not verified by rendering; the file dialog may be unavailable on some Linux setups, in which case Save does nothing.
- Highlighting: the editor draws no syntax colors unless gpui-kit is built with `tree-sitter` (JSON grammar, MIT) or `syntect`; the workspace now enables `tree-sitter`. Icons likewise need an `AssetSource` (`crates/es-deck/src/assets.rs`). The kit's `Assets` embeds only the 106 icons in its `default-icons.txt`, so any other `IconName` has to be listed in `ExtraIcons`; `Lock` and `LockOpen` were missing and drew nothing until they were added. Both were verified only by compiling; not yet seen rendered.
- Console tabs: kept as the hand-drawn strip, not `gpui_component::TabBar`. `Tab::icon` draws the icon *instead of* the label (`tab.rs` only renders the label when `icon` is `None`), so icon+label tabs silently lose their names; `Tab` also has no context-menu hook, which would drop Rename/Delete. The strip stays a flex row with an active tint, a close button and the Rename/Delete menu; `Ctrl+Tab` / `Ctrl+Shift+Tab` cycle and `Cmd/Ctrl+W` closes. The response view switcher still uses `TabBar`, with the icon in the `prefix` slot so its labels show. Tabs past the panel width are clipped; the shortcuts are the way to reach them.

## Completion popup: icons, footer hint (survey, no code yet)

Goal: match the reference plugin's popup: a kind icon per row, the type right-aligned, and a footer line such as "Press Enter or Tab to replace". Checked in gpui-component / gpui-base 0.9.1; the conclusions still hold in 0.10.0, except that a deprecated item is now struck through.

What the kit gives:
- The popup is `CompletionMenu` in `gpui-component/src/input/popovers/completion_menu.rs`. A row is label + `detail` (muted italic, right). No icon slot and no footer; `CompletionItem.kind` is ignored when drawing. Only two things are configurable from outside: the label highlighter (`Lsp::set_completion_highlighter`, already used for subsequence marks) and the width (`Lsp::completion_menu.max_width`).
- Everything needed to draw the popup (`CompletionMenu`, `CaretAnchoredPopup`, `editor_popover`) is `pub(crate)`. The editor overlay builds it unconditionally (`build_lsp`), and it opens whenever `EditorState::completion_menu_state().open` is true, so a second popup in the app would draw on top of it.
- The state is public: `completion_menu_state()` (open, query, items, revision; doc-hidden), `insert_completion`, `dismiss_completion_overlay`, `route_overlay_action`, `cursor_bounds()` and `prepaint_caret_geometry()` for the anchor. gpui-base documents the revision as "a renderer that mirrors this menu" uses it, so mirroring is an intended use, but gpui-component offers no way to swap its renderer.
- No third-party crate does this: no editor-popup crate exists for GPUI, and the ones that draw lists are not caret-anchored.

Options:
1. Patch the kit's `completion_menu.rs` (copy `gpui-component` into the repo, point `[patch.crates-io]` at it, change the row to add an icon by `CompletionItemKind` and add a footer to `editor_popover`'s content). About 50 lines changed; trigger, debounce, IME, blur and scroll behaviour stay the kit's. Cost: a vendored fork of Apache-2.0 code that has to be re-applied on every kit upgrade (CLAUDE.md already makes upgrades their own commit).
2. Own pipeline in `es-deck`: the provider always returns nothing (so the kit menu never opens), a `completion_popup` module requests from the LSP on `InputEvent::Change`, drops stale answers, draws a `deferred` popup at `cursor_bounds()` and handles Up/Down/Enter/Tab/Esc through its own key context. No fork, but it re-implements trigger, dismissal on blur or cursor move, scrolling and the IME interplay, and the IME check is the open M0 risk.
3. Wait for the kit to add an icon slot and footer. Cheapest; no date.

Recommendation: option 1. It is the smallest change that gets the result, and it keeps the risky behaviour (IME, focus) in code the kit already tests. Nothing else in the app needs the fork. Fall back to option 2 only if the vendored copy proves hard to carry.

Open: the type column depends on the LSP filling `detail` (`es-dsl-lsp` passes `Candidate`'s detail through; not checked that every kind has one). Not verified: none of the above was run.

Decision: the user rejected the vendored fork (option 1) and chose to stay on the stock kit, so the popup keeps no icons and no footer; only the label highlighter is customised. Revisit if the kit adds an icon slot (option 3).

## Per-version index download

- On connect, `es-deck` picks the spec branch for the cluster's `major.minor`, then up to six lower minors of the same major (the spec has no 7.18 or 7.19 branch; 7.17 is the last 7.x). The converted index is cached as `index-<branch>.json` in the config directory.
- Checked against raw.githubusercontent.com: a 7.19.0 cluster tried 7.19 and 7.18 (HTTP 404), downloaded 7.17 and cached it, about 10 s in total.
- `crates/es-deck/assets/index-8.19.json` is bundled and used until the download finishes or when it fails. Regenerate it with `es-deck-schema` from the 8.19 branch's `schema.json`.
- The download URL template can be replaced with `schema-url.txt` in the config directory (`{branch}` is substituted). Not checked against a real mirror.

## Clause-aware field completion and container insertion

- Field policy comes from the schema's container type, not a hand-written keyword table: `FieldDict` values and open keys with `is_field` are inspected for names such as `TermQuery`, `MatchQuery`, `PrefixQuery`, `*RangeQuery`, `Geo*Query`, `SortOptions` and `TermsAggregation`. Unknown containers keep the field list unfiltered rather than guessing.
- Policies (see `FieldPolicy` in `complete.rs`): term/terms/span_term/terms_set -> exact; match and its variants and common terms -> analyzed; prefix/wildcard/regexp/fuzzy/intervals -> string; range -> numeric/date only (PRD A4); geo_* and shape -> spatial; sort -> sortable; aggregation `field` -> aggregatable; `nested.path` -> the nested field itself.
- Value positions get the same treatment: `sort: ["..."]`, `aggs.<name>.<agg>.field` and `nested.path` use the resolved value type plus the parent container. Field arrays with no clause meaning (`multi_match.fields`, `query_string.fields`, `fields`) are only filtered for nested children.
- Nested children (`Field.nested`) are never offered outside a nested query, even when the clause is unknown. `flattened` is treated as keyword-like; `alias` and `join` are `Other` (queryable by name but their target type is not in the mapping entry).
- Object/array insertion: `Candidate.shape` (`Object` / `Array`) is inferred from the declared value type. A union containing a scalar form gets no shape (`sort`, `_source`, `track_total_hits`), two container forms prefer object, array only when every form is an array. `es-dsl-lsp` appends `{}` or `[]` after `": "` for schema keys; field candidates deliberately do not.
- The GPUI Kit ignores LSP snippets and inserts `text_edit` verbatim, so a completion-supplied `{}` leaves the caret after `}`. `Console` watches `InputEditsEvent`: when a replacement inserts text ending in `": {}"` or `": []"` and the caret is at the edit end, it moves the caret one byte left in a spawned task. This covers Enter and mouse acceptance without catching normal typing (the kit auto-closes typed `{`) or pastes (no replaced range).
- Tests: `field_candidates_follow_the_clause` covers term/terms/match/range/prefix/geo/custom/sort, field arrays, aggregation `field`, `nested.path` and value-slot nested filtering; `keys_carry_the_container_shape_but_fields_do_not` covers shapes; `edits_quote_and_replace_what_was_typed` covers LSP edits; headless `accepting_an_object_key_leaves_the_caret_inside_the_braces` covers the end-to-end caret.
- Enter acceptance was corrupting the line in the app, though the headless tests missed it because they did not install the app's keys. `Console` rebinds Enter to its own `Newline` action, whose handler forwards an `Enter` overlay action; the completion menu propagates while accepting (`cx.propagate()` in `completion_menu.rs`), so the same key then ran the kit's `Enter` again with the menu already closed and inserted a newline. The result was an accepted key followed by a line break, with the auto-closed quote left on the new line (seen as stray `"` lines). Fixed by `cx.stop_propagation()` when the overlay reports the key as taken. Headless `a_bare_quote_does_not_open_the_menu` now runs with `bind_keys` so the regression is covered.
- A bare opening quote no longer opens the menu. The kit preselects row 0, so with nothing typed the next Enter accepted the first field and inserted `"field": ` instead of breaking the line. `LspCompletion` returns no items for a character trigger when the text before the caret ends in `"`; typing a character asks again.
- Ctrl+Space is bound to the kit's `ShowCompletions` (`Input && mode == editor`), so an empty object or array can still list its keys/fields on demand; Ctrl+I is bound to the same command because the Chinese IME on Windows takes Ctrl+Space to switch languages (Ctrl+Shift+Space was tried first and reported as doing nothing in the app; it was never confirmed whether the IME or an old build was the cause, so it was dropped for a Ctrl+letter chord, which an input method does not process; whether Ctrl+I reaches the keymap in the real window is unverified), and `Request -> Suggest completions` (also in the request editor's context menu) dispatches it from the menu. An `Alt+` chord was tried as a second binding and does not work on Windows: the backend handles `WM_SYSKEYUP` but not `WM_SYSKEYDOWN`, so Alt combinations never reach the keymap and fall through to the IME as text. Note the action context must be written `Input && mode == editor`; the space-joined key-context form (`Input mode=editor`) is rejected by `KeyBindingContextPredicate::parse`.
- The headless test asserts the whole value, so an accidental newline after acceptance fails it.
- Known gaps: fields inside a `nested` query are still hidden (the mapping stores only a `nested` flag, not the nested path, so it cannot tell which group is open); `alias` target types and aggregation `script` field references are not resolved; `multi_match` field boosts (`title^2`) are not inserted; the benchmark case runner still needs `ES_SPEC_SCHEMA` and was not run against the real index in this environment. Large mappings are no longer cloned on every completion (see the next section) but were not re-measured.

## Ranking, schema documentation, value positions and LSP snippets

- Match ranking replaced prefix-only filtering: exact, then prefix, then case-insensitive prefix, then subsequence (`scr` matches `_score`); non-matches are dropped. Ties stay alphabetical, so the empty-prefix list is unchanged. It applies to body keys, value candidates, query parameters, URL paths and index names.
- `Candidate` carries `doc`, `default` and `deprecated` from the schema property. The LSP item fills `documentation` (markdown, with `Default: ...` and `Deprecated.`) and `deprecated: true`. The in-app popup cannot show any of it: the kit's `CompletionMenu` draws only the label and detail (see the popup survey above).
- New kinds: `FieldValue` for a field name used as a value (`sort`, `_source.includes`, `fields`), inserted as `"name"` without the `: ` that a key gets; `IndexValue` for an index name in a `_bulk` action's `_index` or a `_msearch` header's `index`. The index-name slot is recognised from the endpoint (`/_bulk`, `/_msearch`, `/_msearch/template`) plus the JSON key, not from a hand-written keyword table.
- `_source.includes` bug: accepting a field there inserted `"sku": `; fixed by the `FieldValue` kind (`body_edit` omits the colon and container for it).
- External LSP: `triggerCharacters` are `" { [ , :`. The server decides whether it has candidates, so a trigger inside a string is harmless. It reads `completionItem.snippetSupport` from the initialize params; when set, a key that inserts `{}` or `[]` also inserts a `$0` placeholder and sets `insertTextFormat: Snippet`, so the caret lands inside the container without the app's `InputEditsEvent` workaround. Literal `$` and `\` in the inserted text are escaped. Clients that did not ask for snippets get plain text. Every item carries `sortText` (zero-padded server order) so a client that sorts by it does not undo the ranking.
- Mapping cache: a mapping expires after 60 s but is still served while a background fetch runs; `invalidate()` now keeps the cached tables usable and marks them stale instead of leaving completion blank. `Fields::fields` returns `Arc<[Field]>`, so a completion no longer copies every field name. A completion that misses or uses a stale mapping wakes the console's refresh loop (`ClusterMeta::wanted` over `tokio::sync::Notify`, selected against the 2 s timer with `futures::future::select`), so the first request against a new target waits for a round trip rather than up to a tick.
- Tests: core table tests for ranking, fuzzy fallback, value fields and bulk/msearch index names; LSP tests for snippet expansion, escaping and capability parsing, and the wire test (initialize with `snippetSupport`, assert `"query": {$0}` and `insertTextFormat: 2`); `es-client` tests for the wake-up and for `invalidate()` refetching while still serving the old table.
- Nested scope: nested children used to be hidden everywhere, including inside the `nested` query that can reach them. The engine now reads the enclosing `nested` clause's `path` (query, nested sort and nested aggregation all use `{"nested": {"path": "..."}}`), from the tolerant scanner, and inside that clause offers only `path.*` fields. Outside nested clauses the children stay hidden. Only a `path` written before the cursor is visible, because completion sees the prefix.
- Fuzzy ranking now prefers the tighter match: subsequence hits are ordered by the number of characters they skip, then by label length (`stok` gives `stock` before `in_stock`). Exact and prefix hits keep alphabetical order.
- Boolean values: after a mapping field is accepted, its inline value now offers `true`/`false` when the mapping says the field is `boolean` and the schema says the clause takes a scalar there. The spec writes `<field>: <scalar>` as a clause object with a `value`/`query` scalar property, so `takes_inline_bool` reads that shape (TermQuery.value, MatchQuery.query, terms' element union) instead of a list of clause names; `{"sort": [{"field": ...}]}` is correctly left alone because FieldSort has neither property. The literals are suppressed inside a string, because `"true"` there is a term, not a boolean.
- Source filtering: `_source.includes` and `_source.excludes` now list nested children (`reviews.user`), since source filtering addresses any field path. This is a third `FieldScope` variant (`Source`); query clauses still use `Outer` (children hidden) or `Nested(path)` (only that nested document's fields).
- Checked against the demo index's real mapping (typed by hand into a throwaway probe, not committed): boolean literals appear for `term`/`match`/`terms` on `in_stock`, not for `stock`, not inside a quoted value, and not under `sort`; `_source.includes`/`excludes` include `reviews.user/rating/comment`; the nested scope still lists only `reviews.*`. Remaining gaps seen there: only booleans get literal suggestions (numbers, dates and keyword enums still have none); the `{"field": "asc"}` sort shorthand is not resolved because the spec only models the object form (`{"field": {"order": "asc"}}`); the name in `{"aggs": {"<name>": ...}}` is the user's, so completion there is empty by design; with no mapping loaded every field list is empty and the reason (`NoMapping`) only reaches the LSP log, not the popup.
- New dependencies: `futures` 0.3 in `es-deck` (MIT OR Apache-2.0, already in the tree through GPUI) for `select`; `es-client` enables tokio's `sync` feature for `Notify`.
- Not verified: no external editor has connected over stdio, so snippet expansion is checked at the protocol level only; the 60 s TTL and the wake-up were not observed in the running app (the binary cannot be rendered on this machine); no benchmark was run after the `Arc` change.

## GPUI Kit 0.10.0 upgrade

Upgraded 2026-11-19 from the pinned 0.9.1 to 0.10.0 (`gpui-kit = "=0.10.0"` with the `tree-sitter` feature). `gpui-base`,
`gpui-component`, `gpui-component-macros`, `gpui-kit-assets` and the `gpui-fast` family moved to their 0.10/0.1.17 versions
with it. The app needed no source changes: `es-deck` compiles, and `cargo test --workspace` passes with the same results as
before the upgrade.

Re-checked in the 0.10.0 sources, because the rest of this document was written against 0.9.1:

- `CompletionProvider` is still in `gpui-base` `input/editor/lsp/completions.rs` and still targets `lsp-types` 0.97.
- `CompletionMenu` is still `pub(crate)` at `gpui-component/src/input/popovers/completion_menu.rs`. Rows still draw only
  label and `detail`; `CompletionItem.kind` is still ignored, so the popup survey above stands. The visible change is that a
  deprecated item is struck through. `Lsp::completion_menu.max_width` still caps the width.
- `TableDelegate::perform_sort`, `load_more` and `ColumnSort` keep their paths and signatures in
  `gpui-component/src/table`.
- The default icon bundle is still the 106 names in `default-icons.txt`, so an icon outside it still has to be listed in
  `ExtraIcons`; the asset test in `crates/es-deck/src/assets.rs` confirms the app's list loads.
- The `tree-sitter` feature and its per-grammar features are unchanged.

Not verified: nothing was rendered, so visual changes the kit made in 0.10.0 are not known to us; no changelog ships in the
published crate, and only the APIs this project uses were inspected. The upgrade commit is separate, as CLAUDE.md requires.

## GPUI Kit 0.12.0: doc re-check

The workspace is pinned at `gpui-kit = "=0.12.0"` (commits "Upgrade gpui-kit from 0.10.0 to 0.11.0" and "... from 0.11.0 to
0.12.0"). On 2026-12-03 the version mentions in `CLAUDE.md`, `docs/PRD.md`, `docs/data-browser.md` and `docs/ui-patterns.md`
were moved from 0.10 to 0.12, after re-reading the API claims they make in the `gpui-component` / `gpui-base` 0.12.0 sources
(the 0.10.0 sources were compared with `diff` where noted). Sections above that say "checked against 0.9.1" or "0.10.0" are
history and were left as written.

Re-checked in 0.12.0:

- `Breadcrumb` / `BreadcrumbItem`: still a plain text `label: SharedString` with `on_click` and `disabled`; no icon or custom
  child. The only change from 0.10.0 is an accessibility `disabled` flag. So the `ui-patterns.md` conclusion (build the crumb
  row in `es-deck`) stands.
- `command::{Command, CommandState, CommandGroup, CommandItem}`: `on_confirm(IndexPath, ..)` and `on_cancel` are unchanged,
  and the `on_cancel` doc still says a hosting Dialog does the dismissal. New in 0.12.0: `Command` implements `Sizable` for
  the search field.
- `TableDelegate::perform_sort(col_ix, sort: ColumnSort, ..)`, `load_more` and `ColumnSort` are still in
  `gpui-component/src/table`. `context_menu(row_ix, menu, ..)` still gets only the row index. The first 400 lines of
  `table/delegate.rs` are identical to 0.10.0.
- `progress::Progress` exists (`value`, `color`, `loading`, `accessibility_label`); it was not used or rendered here.
- `CompletionProvider` is still in `gpui-base` `input/editor/lsp/completions.rs`. `CompletionMenu` is now declared `pub struct`
  in `completion_menu.rs`, but its module chain (`input::popovers`) is still `pub(crate)`, so it is still not reachable from
  outside the crate. `completion_menu.rs` does not mention `kind`, so row icons are still not drawn by the kit.

Not verified: no build, test run or rendering was done for this re-check, so the claim that the app compiles and passes on
0.12.0 rests on the upgrade commits, not on this note. Only the APIs named above were read; the rest of the kit's 0.11 and
0.12 changes (including the `gpui-fast` rasterizer behind the icon findings below) were not reviewed, and the visual
conclusions in the typography section were taken on 0.12.

## GPUI Kit 0.13.0: doc re-check

The workspace is pinned at `gpui-kit = "=0.13.0"` (commit "es-deck: upgrade to GPUI Kit 0.13"). 0.13.0 was released on
2026-12-07. The published crate ships no changelog, so the upstream GitHub release notes for `v0.13.0` were used, and the
API shapes named below were read in the `gpui-kit` / `gpui-base` / `gpui-component` 0.13.0 sources. The upgrade moves the
base to gpui-pre 0.3.16 and GPUI Fast 0.1.22, tree-sitter to 0.27, and requires Rust 1.100 (the toolchain file already
pins 1.100.0).

Breaking changes, and what this repo does about them:

- `App::open_window` is asynchronous; `gpui_kit::open_window` returns `Task<Result<(AnyWindowHandle, Entity<V>)>>`.
  The app spawns the open and reports a failure; the headless tests wait for their window through
  `crates/es-deck/src/test_support.rs`.
- `open_dialog` / `open_alert_dialog` return a `DialogId`. Closures that must return `()` end the call with `;`.
- `TextMark` gained `script`; `BlockNode::Root` gained `align` and `indent`. This repo constructs neither.
- Custom tree-sitter grammars must build against tree-sitter 0.27. This repo only enables the kit's `tree-sitter`
  feature and registers no grammar of its own.

Adopted in this repo:

- **Dialogs close by id.** History and Connections both closed "the topmost dialog" after an asynchronous step
  (`close_dialog`); when another dialog was opened in the meantime, that was the one that closed. Each now keeps the
  `DialogId` returned by `open_dialog` and calls `close_dialog_by_id` (`crates/es-deck/src/console.rs`,
  `crates/es-deck/src/connect.rs`). A headless test opens a second dialog while a History pick is queued and checks that
  it survives.
- **Undo grouping.** By default the editor coalesces compatible edits regardless of elapsed time, so a whole typing
  session undoes as one step (`InputBaseState::undo_group_interval`). The console editor and the Data Browser's filter,
  draft and cell editors set a 300 ms interval after which a new undo step starts.
- **`ContextMenu::occlude`.** The tree's context menus use it so the click that dismisses a menu does not reach the row
  underneath.
- **Grouped column headers.** `TableDelegate::th_bg` tints the header of the result table's field columns by their
  top-level object (`user.*`, `http.*`) once the table has 12 or more columns, alternating two low-alpha shades over
  `table_head` (`crates/es-deck/src/hits_table.rs`).
- **Inlay hints.** `es-dsl-core` now produces `InlayHint`s — the mapping type of each field the request names, and the
  allowed values of properties whose enum has at most four members; `es-dsl-lsp` answers
  `textDocument/inlayHint`, advertises it, and cuts the answer to the requested range; the console editor installs an
  `InlayHintProvider` over the same in-process client (`crates/es-deck/src/completion.rs`, `console.rs`). Field
  annotations appear after the name in field-keyed clauses (`"title" (text): "x"`) and after the value in slots that
  name a field (`"field": "title" (text)`); without a mapping they are omitted.
- **Tooltip slide.** `TooltipDefaults::new().with_move_transition(false)` is installed at startup, so a tooltip that
  replaces another appears in its own place instead of sliding from the previous one
  (`crates/es-deck/src/main.rs`).

Relevant to this app, without a code change:

- The text layer no longer panics when a CJK line wraps inside a multi-byte character or next to inline code; the hover
  card and the documentation page render Markdown for a Chinese UI, so this is a direct fix.
- Markdown gained numbered footnotes, `<sup>`/`<sub>`, inline `<code>`/`<kbd>`/`<samp>`/`<a href>`/`<ins>`/`<var>`,
  alignment on HTML blocks, `<dt>`/`<dd>` blocks and a broken-image placeholder.
- The syntax highlighter gives a buffer's first parse a larger synchronous budget and no debounce, and
  `SyntaxHighlighter::styles` no longer allocates per token.
- A virtual list inside a scrolling page takes the wheel; a revealed resizable panel returns at its share and width; a
  dialog takes focus back when its focused control is removed, so Escape still closes it. The Monitoring page shows its
  tables inside a scrolling page and the console uses `h_resizable` / `v_resizable`, so the first two apply.

Available but not adopted:

- `TableState::multi_sort` with `TableDelegate::perform_multi_sort`. The result table still sorts by one column;
  multi-key sorting is a product decision and would need the extra keys in the request's `sort` array.
- `TableState::frozen_rows`: no table freezes data rows yet.
- `Table::id` sets an element id for the plain `Table`; `DataTable` still renders a fixed table id, so it does not
  separate sibling data tables. `TitleBar::window_controls`, `SidebarMenuItem::id`, `SettingsState::query`,
  `MessageScroller`, `Diff`, `WebView`, `SliderState` and `BarChart` changes are in components this app does not use.
- Menus and popovers can extend past the window only with GPUI Fast; this app keeps the default gpui-pre backend.

Verification: the 0.13 upgrade and the adopted changes pass `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace --exclude es-deck-schema` (267
es-deck tests, 50 es-dsl-core tests, 5 es-dsl-lsp tests, plus es-client). `es-deck-schema`'s `completion_cases` needs
`ES_SPEC_SCHEMA` and was not run.

Not verified: the 0.13 release notes were not reproduced item by item; only the APIs this app uses were read, not the
full 0.13 diff. Nothing was rendered or interacted with on a real display, so the Markdown, scrolling, resizable,
header-tint and tooltip changes are known from the source only, and the inlay hints were not seen in the editor.
Multi-column sorting was not tried.

## GPUI Kit 1.0.0: doc re-check

The workspace is pinned at `gpui-kit = "=1.0.0"`, released 2026-12-14. The published crate ships no changelog, so the
GitHub release notes for `v1.0.0` (`gh release view v1.0.0 -R longbridge/gpui-kit`) were used. Only the items named
below were matched against this repo's code (by grep); the 1.0 sources were not read in full.

What 1.0 changes at the platform level:

- The default backend moves from the Kit-maintained `gpui-pre` snapshots to the official standalone GPUI 0.3.0 crates.
  The `gpui-pre` feature keeps its name and now selects them. This app depends only on `gpui-kit`, so no dependency edit
  was needed beyond the version.
- From 1.0 the Kit's own public API follows semantic versioning. GPUI itself is still 0.x and is re-exported, so
  GPUI-level API changes arrive only in 1.x minor releases, with a "GPUI upgrade" section in the notes. Keep the exact
  pin and read those notes before each minor upgrade.

Breaking changes, and what this repo does about them:

- `IconName` is `#[non_exhaustive]`. Nothing here matches it exhaustively; the build is unchanged.
- `Colorize::mix` now weights `other` on all channels. This repo never calls `.mix(`.
- `Sheet::title` takes `'static`, `bundled` feature for `gpui-kit-assets`, `SidebarMenu::children` appending, GPUI Shell
  `set_props` rollback, GPUI Fast Windows manifest: none of these components or backends are used here.
- `cargo check --workspace --all-targets` needed no source change.

Behavior changes that can reach this app, without a code change:

- Scroll areas, including `VirtualList` and the Component scrollables, scroll just far enough to reveal the control that
  gets focus from Tab, arrows, Home/End or Page Up/Down, with no opt-out. This touches the result tables and the console
  panes; check keyboard navigation in the 100k-row table.
- Pasting several lines into a single-line input turns each line break into one space instead of joining the lines
  (connection form fields).
- An input that becomes read-only or disabled clears its undo history.
- The completion menu consumes handled navigation, so one Down moves one item, and a reopened completion is replaced from
  its own trigger. Both concern the console editor's completion popup.

Adopted in this repo:

- **`Field::error` in the connection form** (`crates/es-deck/src/connect.rs`). A missing name and a URL that is empty
  or does not start with `http://` / `https://` now show under their field, and the live region repeats them. Before,
  a missing name was a toast and a bad URL surfaced as a client error after the attempt. A message clears when its
  field is edited (`InputEvent::Change`; `set_value` does not emit it, so filling the form from a saved connection
  clears them explicitly). The timeout field follows the same rule: empty keeps the default, anything that is not a
  positive whole number of seconds is an error and blocks Connect and Save (decided with the product owner; it used
  to fall back to the default silently). Headless tests cover the URL and timeout rules and the show / clear cycle. The form's
  labels now use `Field`'s own label style instead of the earlier muted `text_sm`, which was not looked at on screen.
- **`driver` feature** on `es-deck` (`driver = ["gpui-kit/driver"]`, off by default). With
  `cargo build -p es-deck --features driver` and `GPUI_KIT_DRIVER=stdin`, a debug build takes one command per line
  (`windows`, `find role:button`, `click label:...`, `type`, `key`, `wait`) and answers with JSON. Tried on Windows:
  `windows` and `find` returned the real window and its 49 buttons. Screenshots and recordings need an offscreen
  renderer the kit documents for macOS and Linux only, so they were not available here. `driver::deny_input` is not
  used: it denies a whole window, and the credential form is a dialog inside the main window. The driver acts on
  whatever connection the app restores, so run it against a disposable cluster.

Looked at and not adopted:

- `InputAccessibility::with_expanded`: 1.0 reports an input with a list as a combo box on its own, and this app has no
  custom accessibility node for the completion popup to extend.
- `TreeItem::folder`: the console tree shows an already parsed response, and the targets list is not a `TreeItem`
  tree, so nothing loads lazily there.
- `TextareaState::undo_history(false)`: the console panes are `EditorState` / `InputState`, not `TextareaState`;
  1.0 already clears history for a readonly input.
- `EditorState::set_initial_folded_lines`: decided against default folding of large responses; the View menu's fold
  commands stay the way to fold.
- `TextView::on_selection_change` / `is_parsing`: nothing in the app needs the selection or the parsing state yet.

Available but not relevant: whole-word search toggle (this app has no custom search UI), `Button::active`,
`DockArea::set_center_min_size` / `set_center_emptiable` (no `DockArea`), `Sheet`, `SidebarMenu`, `Breadcrumb`, `Diff`,
`Combobox`, GPUI Shell, and the new Spanish, Arabic, Ukrainian, Danish and French translations (the app ships its own
zh-CN and English strings).

The earlier note "menus and popovers can extend past the window only with GPUI Fast; this app keeps the default gpui-pre
backend" still holds in intent: 1.0 adds `gpui_base::set_popups_beyond_window(false)` for GPUI Fast only, and the default
backend is now official GPUI rather than gpui-pre.

Verification of the upgrade alone: `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings`
pass, and `cargo test --workspace` passes everything except `es-deck-schema`'s `completion_cases`, which needs
`ES_SPEC_SCHEMA` and fails the same way before the upgrade (315 es-deck tests, 98 es-dsl-core tests).

Not verified: nothing was rendered or interacted with on a real display, so the scroll-into-view, paste, completion-menu
and accessibility changes are known from the release notes only. The 1.0 diff against 0.13 was not read beyond the
items above. The visual conclusions in earlier sections were taken on earlier versions and were not re-checked on the
official GPUI backend.

Real-window check of the connection form (Windows, debug build with `--features driver`, `GPUI_KIT_DRIVER=stdin`):

- Method: the driver found and clicked the real controls (`"label:Add connection…"`, the Connect button) and typed into
  the fields. The driver cannot take screenshots on Windows, so the window was captured from outside with `PrintWindow`
  on the process window handle (a full-screen capture was covered by another window, and the process had to be made
  DPI aware first).
- Result: an empty name shows its error under Name and typing clears it; a URL without an http(s) scheme shows its error
  under URL; a timeout that is not a positive whole number shows its error under Timeout; fixing the timeout clears only
  that error and leaves the URL error. Every click happened while at least one error existed, so no request was sent
  and nothing was saved.
- Pitfall: `target/debug/es-deck.exe` was stale on the first run, so the timeout error did not appear. Rebuild with
  `cargo build -p es-deck --features driver` before driving the app.
- Still not verified: the dark theme, larger font sizes, the zh-CN strings, and validation on Save (it was not clicked
  so that no saved connection could change).

## Installer packaging (survey, no code yet)

Today the app ships only as a bare `cargo build --release` binary. Survey order per CLAUDE.md: repo -> GPUI Kit -> standard tooling -> third-party -> hand-written. The repo and GPUI Kit have no packaging support; the options below are third-party cargo subcommands (checked via crates.io and GitHub READMEs on 2026-11-19).

| Tool | Version / last crates.io update | License | Formats | Signing |
|---|---|---|---|---|
| `cargo-packager` (crabnebula-dev) | 0.11.8, 2025-11-27 | Apache-2.0 OR MIT | macOS `.app`/`.dmg`; Windows NSIS `.exe` and WiX `.msi`; Linux `.deb`, AppImage, pacman. No `.rpm` listed | macOS signing identity, notarization credentials and entitlements exist in `MacOsConfig`; Windows signing not verified |
| `cargo-bundle` (burtonageo) | 0.12.0, 2026-09-20 | MIT OR Apache-2.0 (optional Windows signing feature vendors GPL-3.0-or-later `osslsigncode`) | macOS `.app`/`.dmg`; Windows `.msi`; Linux `.deb`, `.rpm`, AppImage | macOS signed in-process, explicitly does not notarize; Windows signing is opt-in |

Notes:
- `cargo-packager` does not build the app; it needs a `before-packaging-command` (e.g. `cargo build --release`). Config can live in `[package.metadata.packager]`, so no new file format is forced on us.
- `cargo-bundle` README calls itself "very early alpha" with an unstable metadata format; it also contradicts itself on `.rpm`.
- `cargo-packager` has been quiet on crates.io for about a year; treat maintenance as unverified (GitHub commit dates were not retrievable).
- Not verified: that either tool works with a GPUI binary (icon, `assets/` resources, Windows `icon.rc` embed), Windows signing options for `cargo-packager`, and any trademark constraint on the installer name (see CLAUDE.md).

Leaning: try `cargo-packager` first (one tool, notarization support), fall back to `cargo-bundle` if it fails on GPUI. Decide after a spike on one platform; do not write per-platform scripts by hand unless both fail.

Open product questions (not decided here): target platforms/formats for first release, whether to sign (needs Apple Developer / Windows code-signing certs), and auto-update (out of PRD scope unless added).

Spike result (Linux/WSL, `cargo packager --release` in `crates/es-deck`, config in `[package.metadata.packager]`):
- `.deb`: works (`target/release/es-deck_0.1.0_amd64.deb`, binary 80 MB, deb 24 MB). Maintainer, Description and `Depends` (from `ldd`) are set in the config; the `Depends` list does not cover libraries loaded with dlopen (Wayland, Vulkan). Not installed or launched.
- AppImage: works (`es-deck_0.1.0_x86_64.AppImage`, 22 MB) once linuxdeploy can resolve every shared lib. The earlier failure was this box lacking `libxkbcommon-x11.so.0` and `libxcb-xkb.so.1`; linuxdeploy needs them on `LD_LIBRARY_PATH` at packaging time. Launch smoke test under WSLg only printed Mesa/EGL warnings for 10 s; window not confirmed.
- Not tried there: signing.
- The bundled index is embedded via `include_bytes!`, so packages need no extra resource files; other ES versions are downloaded at runtime.

Spike result (Windows 11, `cargo packager --release --formats nsis` in `crates/es-deck`, same config):
- Works: `target/release/es-deck_0.1.0_x64-setup.exe`, 11.1 MB (LZMA around the 42.8 MB release binary) after `cargo build --release -p es-deck`. cargo-packager does not build the binary, so a stale `target/release/es-deck.exe` ships as-is.
- The format must be named on Windows: `formats` lists `deb` and `appimage` too, and plain `cargo packager --release` would try to build those.
- Installer defaults (Tauri NSIS template): per-user or per-machine choice, install dir `%LOCALAPPDATA%\elasticsearch-deck` or `%PROGRAMFILES%\elasticsearch-deck`, desktop and Start-menu shortcuts, an uninstall entry under `...\Uninstall\elasticsearch-deck`.
- Unsigned: no code-signing certificate, so SmartScreen warns and the publisher came from config (`publisher` / `copyright` are now set in `[package.metadata.packager]`).
- Verified by extracting `es-deck.exe` from the installer and launching it: the window renders and the tree, badges and editor paint as in the dev build. The installer itself was not run, so installation, shortcuts, uninstall and the registry entry are unverified.

## Typography, text rendering and the look of the console (GPUI Kit 0.12)

Trigger: the console read as raw next to Orca (an Electron app) in the same window size. Measured on Windows 11 at 2x, from screenshots of both apps, rather than judged by eye.

Findings, in the order they mattered:
- **Antialiasing.** The system has ClearType on, so GPUI drew light text over the dark ground with colored fringes (mean chroma of bright pixels 45-60); Orca's text had none (0). The kit exposes `App::set_text_rendering_mode`; the app now forces `Grayscale`. Only Windows was looked at: macOS already draws grayscale text, Linux was not tried.
- **Typeface.** Defaults were Segoe UI and Consolas. Orca bundles Geist (Variable, woff2, found in its install). DirectWrite cannot load woff2, and whether the backends pick weights from a variable font's axes was not checked, so the app embeds the static TTFs from the official `geist` npm package (1.9.2): Geist and Geist Mono at 400, 500, 600 and 700, 1.1 MB in `crates/es-deck/assets/fonts/`. SIL OFL 1.1; the copyright line declares no Reserved Font Name, and the license text ships next to the files (`OFL.txt`). `fonts::families` names them on the theme only when the text system lists them, so a failed registration leaves the defaults instead of an arbitrary fallback. CJK text falls back to the system face; how that looks inside the mono editor was not checked.
- **Tones.** The kit's text is neutral-50 / neutral-950, nearly pure white or black, and its panel is a 7% lift of the ground. Text is now one step softer (`#E5E5E5` / `#262626`) and the dark panel a 5% lift. The table's row line and stripe were measured to be the same RGB as the panel, so rows were separated by padding only; they are now 8% and 2.5% of the text color.
- **Syntax colors.** The dark palette is Borealis `*60` pulled toward grey; punctuation is dimmed per mode (`#929292` dark, `#6B6B6B` light). Tests hold every role and the punctuation to 4.5:1 against the lightest dark ground (`#262626`) and the darkest light ground (`#F2F2F2`). The light palette is Borealis `*100` as published and already passed.
- **`set_value` emits no `Change` event** (documented in the kit and confirmed in its source). Anything keyed to `Change` is stale after `set_value`. The Console response was one such case: its colors were only ever refreshed by `Change`, so the body kept the kit's own colors with keys unpainted. Both write sites now refresh. The Data Browser's Document panel, previously a plain text element, is now a read-only editor painted the same way.
- **Active request marker.** A fill (purple, then neutral) was the loudest thing in the editor. The kit's `RangeDecorationStyle::Frame` traces the union of the lines' text rectangles, so its right edge steps with every line and hugs the text. A box as wide as the longest line, stepping in only for the last line, is painted over the editor from `bounds_for_range` instead (`crates/es-deck/src/active_frame.rs`). The editor answers that call for a line it is not showing (scrolled out, folded) with the caret's position and a one-pixel width; such rows are recognised and dropped. Under folding and scrolling this is reasoned from the source, not observed.
- **Size badges** in the tree: `_cat/indices` also asks for `store.size` (with `bytes=b`) and `_cat/nodes` for `disk.used`, so there is no extra request. Seen on Elasticsearch 7.17 only; 8.x was not checked. A closed index and a node without a size show no badge. The badge takes width from the name, which truncates earlier than before (`.apm-agent-co...`); the tree's default width was not changed.

Tree icons and group headings (checked on Windows at 200% scale, from screenshots of the running app):
- **Why the icons were soft.** GPUI rasterizes an SVG at twice its device size and draws it scaled down (`SMOOTH_SVG_SCALE_FACTOR` in `gpui-fast` `svg_renderer.rs`), so a stroke that is not a whole number of device pixels ends up as grey edges. Lucide's stroke of 2 on a 16px icon is 2.67 device pixels at 200%. The tree also mixed 12px chevrons and field icons, 14px folder chevrons and 16px row icons, each at a different scale of the 24-unit grid, so the weights did not match.
- **What changed.** Every tree icon is 16px and drawn with a stroke of 1.5, which is 2.00 device pixels at 200% and 1.00 at 100%. `AppAssets` serves `tree-icons/<name>.svg` as the kit's icon with that one attribute rewritten, so the toolbar and the rest of the window keep the kit's stroke. Icon color moved from `muted_foreground` to 70% (chevrons 55%) of the text color: a thin line in a pale tone read as washed out.
- **Group headings.** `Consoles`, `Indices` and the rest were a folder icon and a bold 14px title, which read as a file explorer. They are now a chevron, an upper-case 11px semibold label in the muted color, and the count; the rows below keep the icons.
- **Truncated names.** At the old 16rem default width three event-log indices all read `.kibana-event-log-7.17…`, and the tail is what tells them apart. The default width is 18rem (still draggable, and not remembered between runs), and an index name or a field name shows in full on hover (a field shows its dotted path). Groups are separated by a hairline at the top of each heading; extra padding would break the list's one-height-per-row rule. The hover text was not seen: it needs the real pointer, which the screenshot driver does not move.
- **Not changed.** The supersample-then-scale step is in the pinned renderer, so some softness remains by design. 100% scale, macOS, Linux and the dark theme were not looked at, and the 1.5 stroke is reasoned for 100% (1.00 px), not observed.

Still not looked at: macOS and Linux rendering; the light theme beyond the editor, tree and the outline; folding and scrolling with the outline; line height (the editor's 1.5 is a constant in the kit); tabs, status bar and dialogs.

## Monitoring on real 7.x / 8.x clusters (2026-12-03)

Captured the four monitoring responses from fresh single-node clusters: 7.17.29 (darwin-aarch64
tarball, security disabled, port 9201) and 8.19.25 (tarball, Basic auth, port 9200). Both had two
test indices: `it-cluster-a` with two documents and `it-cluster-b` empty. The sanitized captures live
in `crates/es-client/tests/fixtures/monitoring/{7x,8x}/` and are parsed by `monitoring_fixtures.rs`;
the live check is `crates/es-client/tests/it_cluster.rs`, enabled by the `it-cluster` feature.

- Every field the Monitoring page reads is present in both versions. The differences observed do not
  affect parsing: 8.x health has `unassigned_primary_shards`; 8.x node `indices` counters have
  `dense_vector`, `sparse_vector`, `bulk` and `mappings`; 8.x `_stats.indexing` has `write_load` and
  `index_failed_due_to_version_conflict`; 7.x bulk responses still carry `_type`.
- 403 with a role that could only read one index returned, for the four endpoints in order,
  `cluster:monitor/health`, `cluster:monitor/nodes/stats`, `indices:monitor/stats` and
  `cluster:monitor/health`. That matches the page's cluster monitor / index monitor messages.
- Response sizes on the two-index clusters: 8.x was 419 B (health), 9.8 KB (nodes), 6.4 KB (stats),
  1.6 KB (index health); 7.17 was 389 B, 7.2 KB, 3.9 KB and 393 B. curl wall time was 3-18 ms,
  including first-request warm-up and the network, not parser time.
- Synthetic payloads parsed once each: 1000 nodes (405,714 B), 5000 index stats rows (720,594 B) and
  5000 index-health rows (385,013 B). Debug: 30.5 / 50.7 / 20.2 ms and 5.6 ms to merge; release:
  12.8 / 14.3 / 3.9 ms and 2.3 ms. Single-machine measurements, not a benchmark.
- The live test passed on both clusters in 0.42 s.

Not verified: the Docker Compose setup (no Docker daemon was available, so both clusters were
tarballs); multi-node clusters; Elastic Cloud Serverless and restricted managed services, which may
hide or reshape `_nodes/stats`; a real large cluster and the UI at that size.

## Left tree: selection, filter and click model (2026-12-11)

- **Selection followed its position, not its row.** Every relayout (expanding a mapping, folding a
  folder, a filter, a cluster refresh) cleared the delegate's selection, while the kit's list kept
  its own index and highlight. The crumb went stale and the `List`-scoped shortcuts silently stopped
  finding a target. `Targets::relayout` now reads an `Anchor` (folder, row label, field path, alias)
  before rebuilding the lines and looks it up afterwards; a loading line that turns into fields
  falls back to its row. The console hands the result back with `ListState::set_selected_index`
  after the actions that move lines.
- **Click vs Enter.** The kit emits `Confirm` for a click and for Enter with no source field. The
  tree listens for a pointer release on the list container; a confirm that follows one is the
  first click and only selects, a second click on the same line within 400 ms opens it, and Enter
  (no release) opens on the first press. Chevrons stop propagation so their clicks do not count as
  row clicks; before this, Consoles opened on one click, indices needed two and a folder toggled
  on one.
- **Filter.** Matching now includes the aliases bound to a row and the alias a shared run is named
  after, in addition to the label. While a filter narrows a folder its heading reads `matched/total`.
  The kit's default empty state is a bare icon; the tree now says `No matches for “…”` and asks for
  the filter to be cleared. A search highlights its first row without emitting `Select`, so the
  title-bar crumb is recomputed after each filter change.
- Tests: 276 `es-deck` tests pass, including a headless click test (one click keeps the folder open,
  the second closes it), an Enter test, the empty state, and unit tests for anchors, alias matching
  and counts. Not verified: rendered appearance on a display; match highlighting; searching field
  names (mappings load lazily, so only loaded rows could be searched); everything outside the tree.

## Left tree: index facts, data streams and mapping failures (2026-12-11)

- **Index facts ride on the listing that was already read.** `_cat/indices` now asks for `health`
  and `docs.count` beside `status` and `store.size`, so the tree gained a health dot, a document
  count badge and the size it already had without another round trip. A closed index reports no
  health and no document count, and those are left absent rather than painted as unknown.
- **Data streams are a folder of their own.** `GET _data_stream` supplies the names and their
  status, read once per metadata TTL with the index names. A cluster older than 7.9, or a user
  without the privilege, returns 403/404 for it; the read is optional, keeps the previous list and
  never fails the index refresh. Data streams join `Fields::names`, because they are valid index
  expressions for completion (PRD A5); the tree filters them out of Indices before building rows.
  Their rows expand to the mapping like an index row, open in the Data Browser, and start folded.
- **Settings.** An index row's menu gained `Show settings`, which appends `GET <index>/_settings`
  to the REST console. It is a read, so read-only mode keeps it enabled. Data stream rows do not
  offer it.
- **A failed mapping read no longer loads forever.** `ClusterMeta` records a target whose
  `_mapping` read returned a non-200 or failed; the tree draws `Could not load fields` with a
  retry hint instead of `Loading fields…`. Collapsing and reopening the row asks again, and a
  later success replaces the line with the fields. A manual refresh also re-requests the mappings
  of expanded rows.
- Tests: 281 `es-deck` tests, 97 `es-client` tests. Added parse tests for health, document counts
  and data streams, optional-failure tests for `_data_stream`, a failed-mapping test, and tree
  tests for the failed line, data stream expansion, count formatting and the settings request.
- Not verified: a live cluster with restricted `_cat/indices` columns or `_data_stream`; the
  rendered health dot and badge layout in a narrow sidebar; data stream row ordering against a
  large stream list.

## Internationalization (2026-12-14)

- **The kit does not translate the application, but it exposes the machinery.** `gpui-kit` 0.13.0
  re-exports `gpui-component` 0.13.0, which uses `rust-i18n` 4.2.4 and ships
  `gpui-component-0.13.0/locales/ui.yml` with en, it, ja, pt-BR, ru, zh-CN, zh-HK and zh-TW for
  component strings (calendar, pagination, attachment actions, and so on). `set_locale` is
  re-exported from the component and changes the one global locale both crates' `t!` calls read.
- **Integration follows the kit's documented path.** `es-deck` declares `rust-i18n = "4.2"`, calls
  `rust_i18n::i18n!("locales", fallback = "en")` in its crate root, and registers
  `rust_i18n::extend!(gpui_component)` before `gpui_kit::init`, so a `gpui_component.*` key in
  `crates/es-deck/locales/ui.yml` can override a built-in string. Application strings live under
  the `app.*` namespace.
- **Switching is manual past `set_locale`.** GPUI does not track the locale. `Console::set_language`
  applies it, rewrites both the native and the window menu bars, and calls `cx.refresh_windows()`.
  Labels already built into an open dialog (including Settings) keep the old language until the
  dialog is reopened.
- **Scope now is the whole interface.** Every user-visible string in `es-deck` is translated
  (en, zh-CN): menus, rail, tree, console, data browser, monitoring pages, history, settings,
  command palette, connection dialog, tables and notices. Keys are split by surface across
  `crates/es-deck/locales/ui.yml` and the per-module `monitoring.yml`, `console.yml` and
  `misc.yml`; rust-i18n merges the directory. Deliberately untranslated: Elasticsearch
  protocol and state values (cluster health, shard states, node roles, thread-pool names),
  language autonyms, user data (index, field and document values), HTTP methods and paths, JSON,
  shortcut glyphs, and the product name. State values stay in the spelling the cluster reports —
  `green`/`yellow`/`red` in the tree, `Green`/`Yellow`/`Red` and `Started`/`Unassigned` in the
  monitoring tables — because they are data from Elasticsearch, not interface copy; the labels
  around them are localized. The choice is stored in `language.json` next to `appearance.json` and
  applied before the first window is built.
- **Terminology follows the Elastic Chinese sources.** The zh-CN values use the nouns of the
  official Chinese Elasticsearch reference and Kibana's zh-CN bundle: index, shard, primary
  shard, replica shard, data stream, index template, ingest pipeline, thread pool, cluster
  health, JVM, GC, read-only and API key are translated with the wording those sources use.
  Where the two sources disagree, the reference documentation wins (it says "摄取管道" where
  Kibana says "采集管道", and "集群健康" where Kibana says "运行状况"). The reference
  documentation also settles the shard and GC nouns: "活动分片" (not "活跃分片"), "新生代" and
  "老年代" (not "年轻代"), "重定位" (not "迁移"), "冲刷" for flush (not "刷写"), and "段" for a
  Lucene segment. Shim labels such as `monitor` privilege names and `index.max_result_window`
  stay verbatim so they still match what users type in the console.
- **Out of the kit's scope:** date, number, currency and plural formatting, and RTL layout
  mirroring. The component locale files only select strings.
- Tests: 629 keys with matching en and zh-CN values and no placeholder differences (`%{name}`
  sets match per key), language persistence, tests that pin the protocol words the cluster reports,
  and the 303 `es-deck` tests. Deliberate locale fragments (leading spaces, ` · ` separators and
  the trailing `，共 %{total} 条`) are kept as separate keys rather than assembled at call sites.
  Not verified: a rendered run of the Chinese interface; the macOS native menu after a switch
  (only compilation and headless tests ran here).

## Hardening and hygiene candidates (2026-12-14, survey, no code yet)

- **Forbid `unsafe` where there is none.** `#![forbid(unsafe_code)]` in `es-dsl-core` and
  `es-client`.
- **Workspace lints, measure first.** Candidates: `clippy::unwrap_used` and
  `clippy::expect_used` for library crates (tests excepted) and `clippy::await_holding_lock`
  (async requests share state with the UI). Not enabled: the warning count on the current tree
  has not been measured. Enable through `[workspace.lints]` in the root `Cargo.toml`, one lint
  per commit.
- **Fuzzing.** `proptest` over JSON prefixes is already required; add `cargo-fuzz` on the
  tolerant parser only if the property tests prove too shallow.
- **Tools to evaluate under the research-first rule:** `cargo-deny` (licences, advisories),
  `cargo-nextest`, `cargo-machete` (unused dependencies), `cargo-mutants` (test quality for
  `es-dsl-core`). Licence, maintenance and size are not yet checked for any of them.
- **Hand-off wording.** A gate that could not run (missing tool, platform limit) is reported as
  skipped, never as passed.

## GPUI Kit 1.1.0: doc re-check

The workspace is pinned at `gpui-kit = "=1.1.0"`, released 2026-12-21. The notes come from
`gh release view v1.1.0 -R longbridge/gpui-kit`; the 1.1 sources were not read. The notes state there are no breaking
changes for 1.0 code, and `es-deck` needed no source change. The lockfile moves GPUI Fast from 0.1.23 to 0.1.24 and
drops `xim-ctext`, `xim-parser` and `zed-xim`.

Changes that can reach this app without a code change:

- Input: IME composition commits on blur, and caret popups stay inside the window. Both touch the open M0 IME item
  (item 1 in `CLAUDE.md`); that item stays Not verified until it is tried with a real IME.
- Dialog: Enter goes to the focused control first. This can change which button an Enter press reaches in the danger
  confirmation dialog; check it by hand.
- Table, List and Tree gain multiple selection and Table opens the row menu with Shift+F10; neither is wired up here.
- Every labelled component exposes `accessibility_id`. Not used yet.

Verification: `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass.
`cargo test --workspace` run in parallel failed a different `es-deck` UI test on each of two runs
(`shard_recovery_is_read_and_shown_read_only`, `show_template_reads_one_template_and_shows_it`,
`monitoring_samples_while_the_page_is_open_and_running`); the first two pass alone, and
`cargo test -p es-deck --bin es-deck -- --test-threads=1` passes 366 of 366. Whether 1.0.0 shows the same flakiness
was not checked. Nothing was run on a real display, and the Linux `xim-*` removal was not exercised.
