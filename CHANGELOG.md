# Changelog

## [0.2.0](https://github.com/dstoc/shunt/compare/v0.1.1...v0.2.0) (2026-12-03)


### ⚠ BREAKING CHANGES

* **db:** initialize the current schema with stable workflows ([#78](https://github.com/dstoc/shunt/issues/78))
* **cli:** show issue lists as text by default ([#80](https://github.com/dstoc/shunt/issues/80))
* **cli:** use directional block and unblock commands ([#74](https://github.com/dstoc/shunt/issues/74))
* **cli:** rename executor subcommand to execute ([#70](https://github.com/dstoc/shunt/issues/70))

### Features

* **cli:** accept project issue numbers in owner commands ([#68](https://github.com/dstoc/shunt/issues/68)) ([83a508c](https://github.com/dstoc/shunt/commit/83a508c0c1cdb61d46d868df437ce6bc7b7b5683))
* **cli:** discover file artifact versions ([#75](https://github.com/dstoc/shunt/issues/75)) ([8a7ff40](https://github.com/dstoc/shunt/commit/8a7ff40c8423795f648c351803194380826cbe92))
* **cli:** download named file artifacts ([#77](https://github.com/dstoc/shunt/issues/77)) ([8c98aeb](https://github.com/dstoc/shunt/commit/8c98aebb87c19e8de911e50685c09230d72b61fb))
* **cli:** inspect effective client settings ([#73](https://github.com/dstoc/shunt/issues/73)) ([88cbd7b](https://github.com/dstoc/shunt/commit/88cbd7b6257b86137970e761c61edd24b433a784))
* **cli:** inspect folder snapshots ([#79](https://github.com/dstoc/shunt/issues/79)) ([bd0ac14](https://github.com/dstoc/shunt/commit/bd0ac142696bc89ecee0ba9d69b848d444e00fe9))
* **cli:** read comment bodies from stdin ([#71](https://github.com/dstoc/shunt/issues/71)) ([dca168c](https://github.com/dstoc/shunt/commit/dca168cc0888bbb497a3543a8fd849caece58e0a))
* **cli:** show issue lists as text by default ([#80](https://github.com/dstoc/shunt/issues/80)) ([c88060b](https://github.com/dstoc/shunt/commit/c88060bc574fcf2e540c493f885ef18dc2641e4c))
* **issues:** show direct dependents in owner detail ([#76](https://github.com/dstoc/shunt/issues/76)) ([011fa5c](https://github.com/dstoc/shunt/commit/011fa5cae2583fc3923549ef5f6743ec04b9906d))


### Bug Fixes

* **activity:** preserve workflow provenance for actor replay ([#72](https://github.com/dstoc/shunt/issues/72)) ([f508250](https://github.com/dstoc/shunt/commit/f508250b15524093c0d21d0d18e9122149473cc2))
* **cli:** rename executor subcommand to execute ([#70](https://github.com/dstoc/shunt/issues/70)) ([89574aa](https://github.com/dstoc/shunt/commit/89574aac379c40606e63718fee8738c60c444e4a))
* **cli:** use directional block and unblock commands ([#74](https://github.com/dstoc/shunt/issues/74)) ([fabd5d9](https://github.com/dstoc/shunt/commit/fabd5d9393dc82f69b9e9818e4ad481d58667778))


### Code Refactoring

* **db:** initialize the current schema with stable workflows ([#78](https://github.com/dstoc/shunt/issues/78)) ([435a49e](https://github.com/dstoc/shunt/commit/435a49e38962722e374dabc31c00a8706ce330c6))

## [0.1.1](https://github.com/dstoc/shunt/compare/v0.1.0...v0.1.1) (2026-12-03)


### Features

* **activity:** follow the configured external actor queue ([#50](https://github.com/dstoc/shunt/issues/50)) ([62940b3](https://github.com/dstoc/shunt/commit/62940b39cb7817c02119846f59fda7d255ec2b81))
* **activity:** stream resumable activity for one issue ([#16](https://github.com/dstoc/shunt/issues/16)) ([4c3e535](https://github.com/dstoc/shunt/commit/4c3e535be7606dbb9e66bcd37dd84ac61d801759))
* **artifacts:** publish immutable folder snapshots ([#38](https://github.com/dstoc/shunt/issues/38)) ([180662d](https://github.com/dstoc/shunt/commit/180662dc3b2ba152c4da21d454e4af7864a92b81))
* **artifacts:** publish immutable issue-scoped files ([#31](https://github.com/dstoc/shunt/issues/31)) ([d7e7735](https://github.com/dstoc/shunt/commit/d7e773505af361adbb6b36818d7d875ae3458c66))
* **backup:** stage and verify offline SQLite snapshots ([#14](https://github.com/dstoc/shunt/issues/14)) ([ac0ae91](https://github.com/dstoc/shunt/commit/ac0ae91e48aace4cbe01b4d1b875919902cd327a))
* **cli:** follow one issue workflow activity ([#45](https://github.com/dstoc/shunt/issues/45)) ([5e162dc](https://github.com/dstoc/shunt/commit/5e162dc7fc3ebdbd821565592e363707c99995a9))
* **cli:** inspect recorded usage for an exact issue attempt ([#27](https://github.com/dstoc/shunt/issues/27)) ([deaa23c](https://github.com/dstoc/shunt/commit/deaa23c3320ed9e58d9310a45b02740ad3134b2e))
* **dispatch:** route ready work with the instance policy ([#15](https://github.com/dstoc/shunt/issues/15)) ([9c86abf](https://github.com/dstoc/shunt/commit/9c86abfbfeaaab902e07000d946e5949d67b1eb5))
* evaluate bounded routing policies in an import-free Wasm guest ([#10](https://github.com/dstoc/shunt/issues/10)) ([82f2632](https://github.com/dstoc/shunt/commit/82f263237386c723c9c69a6e37da5583fd09e3c9))
* execute and recover the first durable Shunt run ([a10575c](https://github.com/dstoc/shunt/commit/a10575ceaaf5b09b059861bc069e728aa8b779a3))
* **guidance:** freeze scoped prompts and journal evidence at claim ([#33](https://github.com/dstoc/shunt/issues/33)) ([0596290](https://github.com/dstoc/shunt/commit/05962902fb3c13bac5ce953aceecc21c4f48487c))
* **guidance:** list prompt revisions for the direct owner ([#35](https://github.com/dstoc/shunt/issues/35)) ([e48f1e9](https://github.com/dstoc/shunt/commit/e48f1e94174fa7836efbda6468f4a316dfd0283f))
* **issues:** append and read owner comments ([#54](https://github.com/dstoc/shunt/issues/54)) ([619e1dc](https://github.com/dstoc/shunt/commit/619e1dca571cf9f32502c7797fa0f6c0a7e0545f))
* **issues:** authorize run-scoped blocker edits ([#47](https://github.com/dstoc/shunt/issues/47)) ([aa83b30](https://github.com/dstoc/shunt/commit/aa83b306b1d2c8f4f43ecfb0a06e7666ef99b0b7))
* **issues:** cancel and resume unadmitted assignments ([#55](https://github.com/dstoc/shunt/issues/55)) ([8775db8](https://github.com/dstoc/shunt/commit/8775db8d24495ae9839431cb6af319008a1d3f92))
* **issues:** edit task at observed version ([#49](https://github.com/dstoc/shunt/issues/49)) ([c184a44](https://github.com/dstoc/shunt/commit/c184a44787e490b0dad0cd3d0ab2ae2ccd15b7ab))
* **issues:** gate dispatch on direct blockers ([#20](https://github.com/dstoc/shunt/issues/20)) ([18de1cb](https://github.com/dstoc/shunt/commit/18de1cb025d7750ff39907c990aca13b7c138e80))
* **issues:** list and search issues as owner ([#42](https://github.com/dstoc/shunt/issues/42)) ([28b6a1b](https://github.com/dstoc/shunt/commit/28b6a1b13b9d37359543eb09fa90a222ef2bbb49))
* **issues:** quarantine proposed work and confirm blocker handoffs ([#24](https://github.com/dstoc/shunt/issues/24)) ([ed26884](https://github.com/dstoc/shunt/commit/ed26884bfeeb2480b9dd69b72222fe69d282b9a9))
* **issues:** resolve duplicate chains before dispatch ([#22](https://github.com/dstoc/shunt/issues/22)) ([64172eb](https://github.com/dstoc/shunt/commit/64172ebffd4e21e4c069a9b1ffa4bcc11fecd4af))
* **recovery:** fence lost attempts and reserve capacity until verified stop ([#11](https://github.com/dstoc/shunt/issues/11)) ([c0bcf82](https://github.com/dstoc/shunt/commit/c0bcf827ec9abc9eb9c1a5127915ef075f46312e))
* **restore:** hold dispatch until the owner activates a restored copy ([#34](https://github.com/dstoc/shunt/issues/34)) ([e7f5015](https://github.com/dstoc/shunt/commit/e7f5015d81df8782a4cf9dc2e8ff3211df9ce007))
* **runner:** admit one slot from a versioned capability declaration ([#26](https://github.com/dstoc/shunt/issues/26)) ([fac182e](https://github.com/dstoc/shunt/commit/fac182e6aad599d6263823a8f3fa556cb0336e94))
* **runner:** verify descendant stop before taking more work ([#9](https://github.com/dstoc/shunt/issues/9)) ([0aae92a](https://github.com/dstoc/shunt/commit/0aae92a5698f87e1e12a7af2b7867ee3f23077b3))
* select dispatch candidates from available runner capacity ([#6](https://github.com/dstoc/shunt/issues/6)) ([f3afe26](https://github.com/dstoc/shunt/commit/f3afe263adf747e26ca8f6ea17bcb27f0392ada3))
* separate issue status from run outcome ([a177165](https://github.com/dstoc/shunt/commit/a177165d71f54171bf8af3b6997c6f6d929cf6cf))
* **server:** report loopback liveness and SQLite readiness ([#28](https://github.com/dstoc/shunt/issues/28)) ([f4e7dc1](https://github.com/dstoc/shunt/commit/f4e7dc173d84c5c0318ab6155b8794ccdccf101c))
* **usage:** export settled attempts by time window ([#46](https://github.com/dstoc/shunt/issues/46)) ([bb7254c](https://github.com/dstoc/shunt/commit/bb7254c5e0b0a9bc73629a845e7ea4cf0ba9f0c0))
* **workflow:** complete issues with scoped versioned transitions ([#13](https://github.com/dstoc/shunt/issues/13)) ([a2d3db7](https://github.com/dstoc/shunt/commit/a2d3db7d9f0d0a5e81997a46b961bda67a797d3c))
* **workflow:** pin exact evidence on configured activation ([#43](https://github.com/dstoc/shunt/issues/43)) ([853d3df](https://github.com/dstoc/shunt/commit/853d3df4e9cc93a4955945ef52ee9b00596a2868))
* **workflow:** pin imported revisions and require explicit activation ([#29](https://github.com/dstoc/shunt/issues/29)) ([a362a16](https://github.com/dstoc/shunt/commit/a362a16fc3343ac729287ab2e41db031a79aefd5))
* **workflow:** resolve named actions from pinned definitions ([#48](https://github.com/dstoc/shunt/issues/48)) ([9274937](https://github.com/dstoc/shunt/commit/9274937e0314028ddd14012bd0152b1c7444e069))
* **workflow:** support configured reopen and rework ([#51](https://github.com/dstoc/shunt/issues/51)) ([8d49574](https://github.com/dstoc/shunt/commit/8d49574576c7ec0da7da19eeca42514a86b8e168))


### Bug Fixes

* **backup:** validate recorded activity links ([#57](https://github.com/dstoc/shunt/issues/57)) ([c844352](https://github.com/dstoc/shunt/commit/c844352fb974d1384263ee1b53d025a7253c61f9))
* **cli:** explain issue IDs and restore holds ([#59](https://github.com/dstoc/shunt/issues/59)) ([4a91c6f](https://github.com/dstoc/shunt/commit/4a91c6f737a8c64ba22d7702c07b2421b6781304))
* **cli:** explain oversized actor queue recovery ([#60](https://github.com/dstoc/shunt/issues/60)) ([e2e31aa](https://github.com/dstoc/shunt/commit/e2e31aa78c8666d9d42e9908ba45d1e7abda8ff6))
* **executor:** bind run reports to the admitted execution ([#32](https://github.com/dstoc/shunt/issues/32)) ([37d40ae](https://github.com/dstoc/shunt/commit/37d40aee7a536264ef663715585aaca664ac59a5))
* **executor:** capture usage per execution attempt ([#39](https://github.com/dstoc/shunt/issues/39)) ([c798142](https://github.com/dstoc/shunt/commit/c798142398b16c38206d775f4edddc7627f70ced))
* **executor:** settle after inherited pipes outlive the harness ([1c0e888](https://github.com/dstoc/shunt/commit/1c0e888f52d7da02276b8882e7e0e49bd88272ca))
* **restore:** block run-authored workflow completion while held ([#36](https://github.com/dstoc/shunt/issues/36)) ([1b9a07a](https://github.com/dstoc/shunt/commit/1b9a07aac35e72f1c1edd9e2d7e7ce5c11f111d8))
* **server:** drain streams and close SQLite on shutdown ([#19](https://github.com/dstoc/shunt/issues/19)) ([1c37216](https://github.com/dstoc/shunt/commit/1c37216bf6166716b60426c27d74c72c5d594708))
