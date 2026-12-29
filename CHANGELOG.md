# Changelog

## [0.4.1](https://github.com/starness-dev/starness/compare/v0.4.0...v0.4.1) (2026-12-29)


### Features

* **cli,ir,runtime:** Statechart-Native Unix/Agent CLI contracts, cloud trace fixes, and shared runtime helpers ([#102](https://github.com/starness-dev/starness/issues/102)) ([ff74868](https://github.com/starness-dev/starness/commit/ff74868d38771e63c8657f45e6c2f8354ef4678d))
* **cli:** upsert --project deploy and statechart-native milestone stream for cloud run ([f771a33](https://github.com/starness-dev/starness/commit/f771a337c8042f7a8decb76077da8b6ce1b90fa8))
* **serve:** add /statecharts routes, accepted_events schemas, and client updates ([b0d60ee](https://github.com/starness-dev/starness/commit/b0d60ee06cf31f7b737176debbbf10e0ff675a5c))
* **ui,ir,runtime:** statechart-native Web UI, SimplifiedGraph IR, and typed event schemas ([#101](https://github.com/starness-dev/starness/issues/101)) ([a98209d](https://github.com/starness-dev/starness/commit/a98209d724a4a95b8d47302c45077539ef899a96))


### Bug Fixes

* **pricing:** refresh vendored models.dev snapshot ([#103](https://github.com/starness-dev/starness/issues/103)) ([46dcc9e](https://github.com/starness-dev/starness/commit/46dcc9e3bee241b42f6b6aeda8349d2603401a85))
* **runtime:** map CloudflareWorkersAi to OpenAI adapter and retry pre-response errors ([a791b31](https://github.com/starness-dev/starness/commit/a791b31e9361478e21908ff9758e323aebad1f60))
* **runtime:** retry pre-response reqwest errors inside genai WebStream too ([d7827e6](https://github.com/starness-dev/starness/commit/d7827e6d75e6f60f4353761c57f6786a5718ddcf))

## [0.4.0](https://github.com/starness-dev/starness/compare/v0.3.0...v0.4.0) (2026-12-23)


### Features

* **cli:** add cloud login, secrets, triggers, domains, exec, console, and skill docs ([#97](https://github.com/starness-dev/starness/issues/97)) ([22e5f5e](https://github.com/starness-dev/starness/commit/22e5f5e5723d719309f2dc035aa4f4a1b2f9de73))
* **cli:** add cloud status, deploy, run, and logs commands ([#94](https://github.com/starness-dev/starness/issues/94)) ([43e671b](https://github.com/starness-dev/starness/commit/43e671bc62454155a9431fdc971884e0d6b45144))
* **runtime:** ACP gateway config, child env stripping, and UID/GID drop ([#96](https://github.com/starness-dev/starness/issues/96)) ([4ce9a8f](https://github.com/starness-dev/starness/commit/4ce9a8fdf795f3aabce7c6a3408605fd3aa8a783))
* **runtime:** CloudTimerScheduler callbacks, decide gateway routing, and Mistral/Crusoe providers ([#95](https://github.com/starness-dev/starness/issues/95)) ([de7d901](https://github.com/starness-dev/starness/commit/de7d901cdae8a3dfe67340145b67e7346ba3e9b6))
* **runtime:** hyper serve_charts_http, POST /reload, KeepAwakeHook, and AI gateway llm routing ([#90](https://github.com/starness-dev/starness/issues/90)) ([7d14e35](https://github.com/starness-dev/starness/commit/7d14e35879623e3d7e09bee8cd1119b0cd372040))


### Miscellaneous Chores

* bump next release to 0.4.0 ([#98](https://github.com/starness-dev/starness/issues/98)) ([a2d7daa](https://github.com/starness-dev/starness/commit/a2d7daad10a97549582b4f6a0f441eec845d77b6))

## [0.3.0](https://github.com/starness-dev/starness/compare/v0.2.2...v0.3.0) (2026-12-21)


### Features

* **benchmarks:** add 3-way spreadsheet enrichment benchmark and docs walkthrough ([#72](https://github.com/starness-dev/starness/issues/72)) ([32e6c65](https://github.com/starness-dev/starness/commit/32e6c651297f7e41d9e15161230220767a026cf2))
* **ir,starlark,runtime:** add @starness/clock and scale-to-zero TimerScheduler/wake endpoints ([#79](https://github.com/starness-dev/starness/issues/79)) ([75b7236](https://github.com/starness-dev/starness/commit/75b72363f4ac2f79610fc0d1a94f80060fe79433))
* **runtime,channels,ci,docs:** harden ?after= SSE trace resume and make channels a pure MESSAGE transport with local cursor state ([#81](https://github.com/starness-dev/starness/issues/81)) ([7369421](https://github.com/starness-dev/starness/commit/736942125268aadafcd95b14820eff4d57d386d4))
* **runtime,cli,ui,docs:** add serve auth/CORS hardening, crash-safe opt-in purge, and progressive-disclosure docs ([#83](https://github.com/starness-dev/starness/issues/83)) ([e19737e](https://github.com/starness-dev/starness/commit/e19737e547dc16d40f070a2c47c6ae2e27de2cbd))
* **runtime,cli:** add versioned headless JSON contracts, programmatic API, and structured multi-trial eval reporting ([#82](https://github.com/starness-dev/starness/issues/82)) ([b8dc0b5](https://github.com/starness-dev/starness/commit/b8dc0b56e7bf0608502f4a692b0470e7e3c2a524))
* **statechart:** expose child usage report and duration_ms on invoke_statechart ([#69](https://github.com/starness-dev/starness/issues/69)) ([c7e9ac1](https://github.com/starness-dev/starness/commit/c7e9ac189d5afa64011212095135f4f7895184d3))


### Bug Fixes

* **ir,starlark,ui,cli:** isolate client drafts, fix review anchors, and keep .ui.json open to dynamic widgets ([#80](https://github.com/starness-dev/starness/issues/80)) ([242c728](https://github.com/starness-dev/starness/commit/242c7281e674367085b1f08c9c2701f371a4b182))


### Architecture & Refactoring

* **ir,runtime,cli,ui:** add InstanceStore, decoupled BlobStore, and content-type-aware HTTP/MCP media decoding ([#78](https://github.com/starness-dev/starness/issues/78)) ([34aa430](https://github.com/starness-dev/starness/commit/34aa43027b50e5255e32f35dfc41018bb51ce0cc))
* **ir,runtime,cli:** add typed billing, BudgetOverride, persisted SQLite usage ledger, and hierarchical suite budgets ([#75](https://github.com/starness-dev/starness/issues/75)) ([ea1170f](https://github.com/starness-dev/starness/commit/ea1170f19aa0ee41c314c8d86d7971c5502bf0a8))
* **ir,runtime,starlark:** add starness_ir::model, StatePath, and algebraic StateNodeDef ([#64](https://github.com/starness-dev/starness/issues/64)) ([e9afa4f](https://github.com/starness-dev/starness/commit/e9afa4f4f4b29f9307e9aae3d48889ed70d34c76))
* **ir,starlark,runtime,cli,ui:** add canonical conversation IR, env bridge token, and ACP permission policy ([#77](https://github.com/starness-dev/starness/issues/77)) ([8a4e15e](https://github.com/starness-dev/starness/commit/8a4e15e9b2edd898a99a50a79683ba5ff1fd60b4))
* **ir,starlark,runtime,cli:** add typed secret ontology, full-outcome redaction, and OAuth refresh scrubbing ([#74](https://github.com/starness-dev/starness/issues/74)) ([defdb9d](https://github.com/starness-dev/starness/commit/defdb9dbed4c23886bcc15a488a10446f6a120d8))
* **ir,starlark,runtime:** add BuiltinService, ServiceRef, EmitPayload, and fix decide grader ([#66](https://github.com/starness-dev/starness/issues/66)) ([f230b0e](https://github.com/starness-dev/starness/commit/f230b0e682f75436108a0929ada8f47dc280641b))
* **ir,starlark,runtime:** add typed launch input, on_final, structured child cancel, and explicit branch identity ([#76](https://github.com/starness-dev/starness/issues/76)) ([2800f2d](https://github.com/starness-dev/starness/commit/2800f2d7375a378253eb2f5e08309c7f32759504))
* **ir,starlark,runtime:** centralize schema ontology in starness_ir::schema ([#65](https://github.com/starness-dev/starness/issues/65)) ([31424c7](https://github.com/starness-dev/starness/commit/31424c7c147cc44eb6faeb2215539f6b011c9a42))
* **ir,starlark,runtime:** replace invoke JSON sentinels with EffectSpec and unified callables ([#68](https://github.com/starness-dev/starness/issues/68)) ([d9744ea](https://github.com/starness-dev/starness/commit/d9744ea9e2efd14c3200d8e9dd8358df6e813213))
* **runtime,cli:** replace ambient scopes with ExecCtx and EffectDriver ([#73](https://github.com/starness-dev/starness/issues/73)) ([eb17d68](https://github.com/starness-dev/starness/commit/eb17d6865ba11db300a139497d7be6ecb09b6529))
* **runtime,cli:** replace xstate-statemachine with owned Harel engine ([#71](https://github.com/starness-dev/starness/issues/71)) ([c3a100f](https://github.com/starness-dev/starness/commit/c3a100f701c1f426a27d7041176b1f569eb9a889))
* **starlark,ir,cli:** isolate internal hooks, unify BUILTIN_MODULES, and consolidate MachineSpans ([#67](https://github.com/starness-dev/starness/issues/67)) ([02a7835](https://github.com/starness-dev/starness/commit/02a7835df74c67b9c84b7cd40a99e068e2ac24c3))


### Miscellaneous Chores

* **release:** target 0.3.0 in release-please-config.json ([#89](https://github.com/starness-dev/starness/issues/89)) ([059ee25](https://github.com/starness-dev/starness/commit/059ee25e83eb0da81c052313ac5674b64b4f5eab))

## [0.2.2](https://github.com/starness-dev/starness/compare/v0.2.1...v0.2.2) (2026-12-15)


### Bug Fixes

* **pricing:** refresh vendored models.dev snapshot ([#61](https://github.com/starness-dev/starness/issues/61)) ([665f4a5](https://github.com/starness-dev/starness/commit/665f4a53467a68b0cfa8d97077b9e5418c929a53))
* **runtime:** kill exec process groups on timeout/drop and resolve dynamic final outputs in tests ([#57](https://github.com/starness-dev/starness/issues/57)) ([e2703cf](https://github.com/starness-dev/starness/commit/e2703cf100fa2e93bd002a9181f89fe49c84e40a))

## [0.2.1](https://github.com/starness-dev/starness/compare/v0.2.0...v0.2.1) (2026-12-14)


### Features

* **docs:** outcome-first homepage redesign, Pure Constellation diagrams, and static guarantees ([#52](https://github.com/starness-dev/starness/issues/52)) ([fcaaff8](https://github.com/starness-dev/starness/commit/fcaaff81084f06e8c70e88311faac9979a12ba59))
* **docs:** UX, onboarding, SEO, GEO, and visual polish across starness.dev ([#53](https://github.com/starness-dev/starness/issues/53)) ([c498f96](https://github.com/starness-dev/starness/commit/c498f968da2084e3a255dede5dc9272422915a4f))
* rich spanned check diagnostics, colored summaries, and live LSP squiggles ([#49](https://github.com/starness-dev/starness/issues/49)) ([63080f2](https://github.com/starness-dev/starness/commit/63080f202cae342011a20beec2855fead2d4b34f))


### Bug Fixes

* **channels:** install rustls aws-lc-rs provider, replace Discord adapter with serenity, and fix REACT reactions ([#55](https://github.com/starness-dev/starness/issues/55)) ([356f062](https://github.com/starness-dev/starness/commit/356f0622908bff9ea4272d5e2e4cf951b75cc930))
* **docs:** disable PostHog off starness.dev domains ([#54](https://github.com/starness-dev/starness/issues/54)) ([53d0ad6](https://github.com/starness-dev/starness/commit/53d0ad62e28ed5fc858e175eca35e2943d527601))

## [0.2.0](https://github.com/starness-dev/starness/compare/v0.1.8...v0.2.0) (2026-12-09)


### Features

* add invoke_statechart(...) for typed vertical multi-statechart composition ([#43](https://github.com/starness-dev/starness/issues/43)) ([#45](https://github.com/starness-dev/starness/issues/45)) ([2e62476](https://github.com/starness-dev/starness/commit/2e624761019cb8c96b895db143a15fbc56838ada))
* **channels:** add starness-channels bridge, dynamic emit_event, and starness-claw catalog workflow ([#38](https://github.com/starness-dev/starness/issues/38)) ([ca2de81](https://github.com/starness-dev/starness/commit/ca2de81d51d63e560c85dc205b992fec0d23b49b))
* unified models.dev catalog, decide/llm model validation, starness models CLI, and eval service error counts ([#46](https://github.com/starness-dev/starness/issues/46)) ([16e17e8](https://github.com/starness-dev/starness/commit/16e17e8b28f38491f3164e27de39b4091dae24e9))


### Miscellaneous Chores

* release 0.2.0 ([0f192a3](https://github.com/starness-dev/starness/commit/0f192a3e6df2b7eb15b8dd933eeae417795dc223))

## [0.1.8](https://github.com/starness-dev/starness/compare/v0.1.7...v0.1.8) (2026-12-07)


### Features

* **gepa:** add self-checking chart_author.star and StarnessHyperTauGepaAdapter ([#36](https://github.com/starness-dev/starness/issues/36)) ([97bceb6](https://github.com/starness-dev/starness/commit/97bceb65cd747e0803a8a9e0ebd023902b1ca9ea))

## [0.1.7](https://github.com/starness-dev/starness/compare/v0.1.6...v0.1.7) (2026-12-06)


### Bug Fixes

* **release:** build Linux tarballs on Ubuntu 22.04 for glibc 2.35+ compatibility ([#31](https://github.com/starness-dev/starness/issues/31)) ([c9b0364](https://github.com/starness-dev/starness/commit/c9b0364410177f346f53cf5e82acb1921e8468bb))

## [0.1.6](https://github.com/starness-dev/starness/compare/v0.1.5...v0.1.6) (2026-12-06)


### Features

* add @starness/eval, starness eval, and Harbor ATIF trajectory export ([f2748d5](https://github.com/starness-dev/starness/commit/f2748d507d8cf8aa0f4441288f9b7e0bdc178b26))
* **gepa:** add make_starness_reflection_lm for OS Keychain support and use uv in docs ([72bbd56](https://github.com/starness-dev/starness/commit/72bbd5695d15240330c9b5ed2508f42a9e8efa42))
* **gepa:** add starness-gepa reflective optimization adapter and docs ([c9c5008](https://github.com/starness-dev/starness/commit/c9c50085ae238c5200ea3005f230101edbda6966))
* **gepa:** add starness-gepa reflective optimization adapter and tests ([9c00376](https://github.com/starness-dev/starness/commit/9c00376d98decee05468f07e2c1a221d11d67225))
* **gepa:** add StarnessHarborGepaAdapter for Harbor/Terminal-Bench optimization ([5651c8e](https://github.com/starness-dev/starness/commit/5651c8e89602737478df227544877294f6c745ab))
* **harbor:** add starness-harbor adapter and headless Terminal-Bench harness ([c416f89](https://github.com/starness-dev/starness/commit/c416f8984d07eb8035e5ebc303c0cb392ba16d7e))


### Bug Fixes

* **harbor:** fix invoke_all batch result parsing, add StarnessHostAgent, and update Harbor 0.28 CLI flags ([47d3aaf](https://github.com/starness-dev/starness/commit/47d3aaf5a8a0cfa9efe279bde26630ac1d3776d2))

## [0.1.5](https://github.com/starness-dev/starness/compare/v0.1.4...v0.1.5) (2026-12-06)


### Features

* add starness inspect and run pre-flight secret checks ([#9](https://github.com/starness-dev/starness/issues/9)) ([29e5ea2](https://github.com/starness-dev/starness/commit/29e5ea2d45632037c698fb576b54eb52510f34f6))
* **catalog:** add 16 verified workflows, starness.json manifest, and CI verification ([#18](https://github.com/starness-dev/starness/issues/18)) ([6d0d805](https://github.com/starness-dev/starness/commit/6d0d805c2b2abaadaf42f668804d834c9c2daefe))
* **cli:** add starness pull subcommand for Git-native workflow distribution ([#19](https://github.com/starness-dev/starness/issues/19)) ([a074cf9](https://github.com/starness-dev/starness/commit/a074cf90d04386000d11e6dc1aaa95070e5323b3))
* **docs:** add PostHog analytics, cookie consent, BaseLayout, and updates signup ([#21](https://github.com/starness-dev/starness/issues/21)) ([d3c67c4](https://github.com/starness-dev/starness/commit/d3c67c42fae8a309c5388f6352b4c50154adf275))
* **docs:** default PostHog to cookieless always until cookies are accepted ([#22](https://github.com/starness-dev/starness/issues/22)) ([75e96bf](https://github.com/starness-dev/starness/commit/75e96bf55f5bb559cbfdff242fa3fec5c41c2f36))
* **dsl,runtime:** add dynamic agent_spec, provider-neutral decision_model, and agy read-only sandbox ([#13](https://github.com/starness-dev/starness/issues/13)) ([d163ea4](https://github.com/starness-dev/starness/commit/d163ea40c9769a34a75ea0dd86d8f9a2abc1a724))
* enable Starlark json global, fix Codex usage & LLM keychain fallback, and improve CLI/TUI UX ([#15](https://github.com/starness-dev/starness/issues/15)) ([08840df](https://github.com/starness-dev/starness/commit/08840dfb3191839791597e8618116c9717e0bca1))
* **releases:** add Starness release post generator, docs Releases section, and CI automation ([#24](https://github.com/starness-dev/starness/issues/24)) ([f73518b](https://github.com/starness-dev/starness/commit/f73518b37327bfd4c1a9b4a89a81b31358fc06a1))
* **site:** add standalone starness.dev/catalog gallery with Mermaid diagrams, SEO, and GEO ([#20](https://github.com/starness-dev/starness/issues/20)) ([56c1914](https://github.com/starness-dev/starness/commit/56c19149c4006023abdf27b7a39b8bb9f5b19dbb))


### Bug Fixes

* **ci:** serialize release-please runs and allow publish on workflow_dispatch ([#16](https://github.com/starness-dev/starness/issues/16)) ([3c48a26](https://github.com/starness-dev/starness/commit/3c48a26d992924c604420f76efbec99e3daa7528))
* **site:** wrap catalog pages in BaseLayout for PostHog and CookieBanner ([#23](https://github.com/starness-dev/starness/issues/23)) ([64934f9](https://github.com/starness-dev/starness/commit/64934f90d3fb101ecd675acad8bd20426c650b50))

## [0.1.4](https://github.com/starness-dev/starness/compare/v0.1.3...v0.1.4) (2026-12-04)


### Features

* **cli:** add starness test subcommand and TestSuite check support ([ecf7221](https://github.com/starness-dev/starness/commit/ecf7221fc1a55f94e8da2cc576dfe14bb64f40ef))
* **runtime:** add deterministic StubInvoker and offline scenario runner ([69e2890](https://github.com/starness-dev/starness/commit/69e2890c9c390eb8df4f6c9c9e9d3b8fdc9f2ed7))
* **starlark:** add @starness/test DSL, TestSuite IR, and static validator ([7b10a3e](https://github.com/starness-dev/starness/commit/7b10a3e67c51fb7eeb363d015190fef77f7c0fb9))
* token & cost reporting, models.dev pricing catalog, and optional budgeting ([#6](https://github.com/starness-dev/starness/issues/6)) ([d5985a8](https://github.com/starness-dev/starness/commit/d5985a80b9e06b63ecab7ac4148bde61ac196608))

## [0.1.3](https://github.com/starness-dev/starness/compare/v0.1.2...v0.1.3) (2026-12-01)


### Features

* **starlark:** add StateChart/statechart() and single-export auto-discovery ([39ab5b7](https://github.com/starness-dev/starness/commit/39ab5b731cb62ebadcb5920613768e1fff495e82))

## [0.1.2](https://github.com/starness-dev/starness/compare/v0.1.1...v0.1.2) (2026-11-28)


### Features

* **starlark:** add parallel_state(branches = ...) shorthand for single-invoke parallel regions ([41f6fca](https://github.com/starness-dev/starness/commit/41f6fca288ece03e68041bda493d89b0dcf534bf))

## [0.1.1](https://github.com/starness-dev/starness/compare/v0.1.0...v0.1.1) (2026-11-27)


### Bug Fixes

* **mcp,release:** handle headless Linux keyring gracefully and use macos-15 runner ([126b005](https://github.com/starness-dev/starness/commit/126b005e552e651420827bbe8c0e2180f7df25ab))

## 0.1.0 (2026-11-27)


### Features

* add invoke, always, after, history, on_done, state_in, and built-in actions ([f167d29](https://github.com/starness-dev/starness/commit/f167d2909e55c8c2dc50a05fcfd852bdff1cde91))
* **cli:** add --trace JSONL streaming flag to starchart run ([7b1fc97](https://github.com/starness-dev/starness/commit/7b1fc974ccde6eb0b5e0f0758b14f54566d0235e))
* **cli:** add --ui view-sheet support and fullscreen Ratatui TUI ([cf8c1b5](https://github.com/starness-dev/starness/commit/cf8c1b53ddd536d7a41b4685b94604d50efbdab0))
* **cli:** add acp agent subcommand, async/context flags, and multi-agent ACP example ([ac2e1f3](https://github.com/starness-dev/starness/commit/ac2e1f3f8316f3d93f475dba8ca3b1aa3169d63d))
* **cli:** add interactive terminal TUI (starness run -i) for json-render specs and fallback event picker ([cde414e](https://github.com/starness-dev/starness/commit/cde414e7727235ce999b728f39b5894fbdef47b2))
* **cli:** add live --events-stdin event ingress and leaf final_state trace outputs ([e8ae389](https://github.com/starness-dev/starness/commit/e8ae389eb1322d3bf77be27c3cbd9645cf578812))
* **cli:** add mcp-bridge subcommand and full plan/review/implement/test workflow ([64230fe](https://github.com/starness-dev/starness/commit/64230fe3e8d1fafa2f22147b71085990d2750c25))
* **cli:** add starchart secrets keychain subcommand and E2E tests ([7b60b63](https://github.com/starness-dev/starness/commit/7b60b63f82d196016d2154afe7b20e44f0c1c283))
* **cli:** add starness mcp server, starness auth OAuth login, and --machine keychain scoping ([57cc0c5](https://github.com/starness-dev/starness/commit/57cc0c50c08f1706adf411a76d83edc5f87cc8b2))
* **cli:** upgrade Ratatui Table with focus persistence, clickable links, SVG snapshots, and remove Confirm ([b965874](https://github.com/starness-dev/starness/commit/b965874621c113e7046b8dda497b301a4562c267))
* **examples:** add coding_session_llm UI sheet, multi-tool queue, and AI showcase step ([15e9fa8](https://github.com/starness-dev/starness/commit/15e9fa8565b5751a14005cd1e8966685a4184118))
* **examples:** record escalation error details in multi_agent_acp ([d3d5beb](https://github.com/starness-dev/starness/commit/d3d5beb66c1213b009302a86c9e3a2c76ff88066))
* **examples:** upgrade coding_session_llm with parallel safe-first execution, approval gate, and output truncation ([d3db965](https://github.com/starness-dev/starness/commit/d3db965d7e400b42455176181212b4593f79f362))
* initial starchart typed Starlark statechart engine ([1e1396e](https://github.com/starness-dev/starness/commit/1e1396e248b335ddbe5feb8dba6f3ff7fe3b67a1))
* **ir,starlark:** add @starness/ui virtual module and static UI event validation ([adfa74b](https://github.com/starness-dev/starness/commit/adfa74b7069f30b341dae7c4093d46f7a19d525e))
* **ir:** validate PromptInput submit and interrupt events in UiViewSheet ([ed27254](https://github.com/starness-dev/starness/commit/ed27254fddcf8815c75965918f34d77df80c2422))
* **mcp:** add @starchart/mcp stdio and streamable HTTP client primitive ([f41979b](https://github.com/starness-dev/starness/commit/f41979b9b108b5e60805ee8c164d7a8f7b91474f))
* **runtime:** add built-in HTTP, exec, and ACP v1 drivers ([df1c595](https://github.com/starness-dev/starness/commit/df1c595cb02933bd11b99daed9efffb5b4460ab8))
* **runtime:** add decision-rs @starchart/decide driver with secret redaction ([ede8185](https://github.com/starness-dev/starness/commit/ede8185e85b87d0b573c25c856093f1d59067293))
* **runtime:** add genai @starness/llm driver with streaming and secret redaction ([cb6bf2b](https://github.com/starness-dev/starness/commit/cb6bf2bb6104df2c3b570f5410bdca3d01d6cd5e))
* **runtime:** add instance-scoped actor traces and lifecycle helpers ([e52007f](https://github.com/starness-dev/starness/commit/e52007ffe0dc8466fa650ee9176cf4179187a18d))
* **runtime:** add lossless TraceHub observer and service progress streaming ([a5e8255](https://github.com/starness-dev/starness/commit/a5e82558d93da75fdbe92381a6d9610b8c6343b8))
* **runtime:** add SQLite instance and trace persistence store ([af59112](https://github.com/starness-dev/starness/commit/af59112e5ea6de9b75e4a13594e7c8d389fb34da))
* **runtime:** add turn-scoped MCP server, nested context records, and ACP session follow-up ([dcfe21e](https://github.com/starness-dev/starness/commit/dcfe21e5a633b545bf04710dc6bd20421653c76a))
* **runtime:** adopt rmcp 3.11 for MCP client, stateless 2026-07-28 server, and OAuth 2.1 keychain auth ([7894d44](https://github.com/starness-dev/starness/commit/7894d445faa02157aee66612385e3156f8aa5177))
* **runtime:** attach optional UiViewSheet to ServeDefinition ([e3bc4e1](https://github.com/starness-dev/starness/commit/e3bc4e15d698c673bd95861e40d4e86920f9841f))
* **runtime:** expose active ui + allowed_events and serve embedded Web Studio ([027e82f](https://github.com/starness-dev/starness/commit/027e82fed2f06cafa6e7b94d05a90d892625bf53))
* **runtime:** implement bounded-concurrency invoke_all batch driver ([e86aff2](https://github.com/starness-dev/starness/commit/e86aff25d497460e88b494b6419a368cbb58d241))
* **runtime:** resolve env, file, and keychain secrets with trace/error redaction ([f8dae4e](https://github.com/starness-dev/starness/commit/f8dae4eaf63d5c6e99e558b50ef28337b59c54d8))
* **runtime:** support multi-turn messages, tool calling, attachments, and caching in @starness/llm ([ce16cfa](https://github.com/starness-dev/starness/commit/ce16cfaaf877e301a20e66238fb07eda8b21fbef))
* **serve:** add HTTP + SSE daemon and resumable --state-file persistence ([449633f](https://github.com/starness-dev/starness/commit/449633f821011c005046dab2e4c4e1cbad3acc79))
* **serve:** add instance file upload endpoint with sanitization and purge cleanup ([9bed1a9](https://github.com/starness-dev/starness/commit/9bed1a97da935c7157d61bfec9be5372c09b30c8))
* **serve:** route multi-machine instances on one port with SQLite persistence ([a31d1d2](https://github.com/starness-dev/starness/commit/a31d1d25984e8645af896ae8d2a45a33bc85388c))
* **starlark:** add @starchart/decide virtual module, providers, and guard helpers ([7ed3f2c](https://github.com/starness-dev/starness/commit/7ed3f2c79c72cd2c629b9d4b6c30adb3404ef5b1))
* **starlark:** add @starchart/secrets DSL module and IR context guard ([57b745c](https://github.com/starness-dev/starness/commit/57b745c67bdb0ce51eae94efb653ac4733b8e6b8))
* **starlark:** add @starness/llm virtual module, schema derivation, and record rehydration ([8f3e99b](https://github.com/starness-dev/starness/commit/8f3e99bf460fe933d04a8dcf7061a9724ec1e8c5))
* **starlark:** add dynamic invoke input builders and @starchart/* stdlib modules ([a0377ab](https://github.com/starness-dev/starness/commit/a0377ab17529feb5f7304f949dbb4e58badb7ad4))
* **starlark:** add invoke_all and batch_item prelude builtins ([6eceb87](https://github.com/starness-dev/starness/commit/6eceb87b9dc199b1d35bdb76582814c6bc7f9fab))
* **starlark:** add MCP tool DSL, record JSON schema derivation, and update/artifact helpers ([142b2af](https://github.com/starness-dev/starness/commit/142b2af37eddfed4812f0cf169ee6e1373a8a90b))
* **starlark:** add typed LlmMessage, LlmAttachment, and attachments_from to @starness/llm ([0926322](https://github.com/starness-dev/starness/commit/0926322081f57b45e6f28da1fda0b3928284252d))
* **starlark:** extend @starness/llm with messages, tools, attachments, and caching ([e7309b3](https://github.com/starness-dev/starness/commit/e7309b3efbe613b64eb7c771db89abe7deef0792))
* **starlark:** strengthen invoke callback typechecking and tool-call field validation ([6b2b987](https://github.com/starness-dev/starness/commit/6b2b987888d1263f5174ed94fe5715f1c93bb04c))
* **tui:** add AI Elements parity and structured TraceHub stream rendering ([304c93e](https://github.com/starness-dev/starness/commit/304c93e526a712abc21e2e9b8404e37481272299))
* **tui:** add live streaming Markdown in Conversation, Button shortcuts, and UI verification tests ([70f4ceb](https://github.com/starness-dev/starness/commit/70f4ceb57ace66c391f6e39b9d28a36014a14a36))
* **ui,tui:** add drag-and-drop file attachments and preserve Conversation scroll position ([0df1bfb](https://github.com/starness-dev/starness/commit/0df1bfb069bb6b044a570d52842b9c8fbccc3243))
* **ui:** add Button shortcut prop, resilient live streaming, and Vitest component suite ([8355174](https://github.com/starness-dev/starness/commit/835517414b0f533dcb1464b3b9effc5e851f0815))
* **ui:** add diagram zoom/pan/expand, clickable links in tables, instance machine labels, and remove Confirm ([ed91ebb](https://github.com/starness-dev/starness/commit/ed91ebb0e273ec255de1c8cb2af39f591528dae9))
* **ui:** add json-render Starness Studio with MarkdownReview and Mermaid diagram ([f85c075](https://github.com/starness-dev/starness/commit/f85c0759fcba9f1d0fb7a69f08f530fbba8692b7))
* **ui:** adopt shadcn AI Elements and polish MarkdownReview and DiffReview ([567513b](https://github.com/starness-dev/starness/commit/567513bad7cff86520d54b0edb5e0a4d2ff0a489))
* **ui:** move Diagram, Trace, and Context into right Inspector pane to match TUI ([b7f7f5e](https://github.com/starness-dev/starness/commit/b7f7f5e34d0d252be222e58b2bf56a9dc63181e0))
* **ui:** stream active turns inside Conversation, preserve scroll, and code-split with rust-embed ([45cb835](https://github.com/starness-dev/starness/commit/45cb8356d11eb2655377d8c45de16c76b226f775))
* **ui:** upgrade Web Studio to 15-widget catalog, per-line MarkdownReview, and active Mermaid highlight ([bd0982e](https://github.com/starness-dev/starness/commit/bd0982eaf2692e8c17b06b421cbd12377228a461))


### Bug Fixes

* **cli:** give display tables flexible height and wrap multi-button ActionBar cleanly ([83485f6](https://github.com/starness-dev/starness/commit/83485f657e5f056e8ffc730f1a1fe53eaad48adb))
* **examples:** use api.bsky.app default endpoint in bluesky_radar.star ([9fdbf0d](https://github.com/starness-dev/starness/commit/9fdbf0d6dd5f74e702236ed9db7d386b48d566b8))
* **release:** use simple release-please strategy with Cargo.toml workspace version updater ([da7c3d0](https://github.com/starness-dev/starness/commit/da7c3d08f7b75dcc999e04d4f574127478061c05))
* **secrets:** hide TTY echo on secrets set and fall back from env to OS keychain ([2328bd9](https://github.com/starness-dev/starness/commit/2328bd95e95ec43b6a803d121439eac13067d8af))


### Miscellaneous Chores

* **release:** set initial-version to 0.1.0 ([1d688ca](https://github.com/starness-dev/starness/commit/1d688caa49eac3379a43c6d1a0b527f62991ed45))
