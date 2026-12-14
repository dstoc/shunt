# Changelog

## [0.5.0](https://github.com/dstoc/shunt/compare/v0.4.9...v0.5.0) (2026-12-14)


### ⚠ BREAKING CHANGES

* **cli:** use positional operands for issue commands ([#387](https://github.com/dstoc/shunt/issues/387))

### Features

* **cli:** use positional operands for issue commands ([#387](https://github.com/dstoc/shunt/issues/387)) ([3b180d6](https://github.com/dstoc/shunt/commit/3b180d640e02ff9581354d27d72399bedc2b7e02))
* **integrations:** authorize issue work on current routes ([723b5a4](https://github.com/dstoc/shunt/commit/723b5a45dc0d55aafa069b3c51339e2c4e0cfb25))
* **issues:** add parent links and inherited blockers ([#389](https://github.com/dstoc/shunt/issues/389)) ([1789c89](https://github.com/dstoc/shunt/commit/1789c89f1f89d348f0f1e53954fc9de78ff0c3d1))

## [0.4.9](https://github.com/dstoc/shunt/compare/v0.4.8...v0.4.9) (2026-12-11)


### Features

* **artifacts:** let admitted runs read evidence in their project ([997ca7b](https://github.com/dstoc/shunt/commit/997ca7bc0486c387e143692ca6f5217ff7884df3))
* **cli:** show project-local blockers to admitted runs before claim ([#383](https://github.com/dstoc/shunt/issues/383)) ([4206a48](https://github.com/dstoc/shunt/commit/4206a485330c02bc4cd9536fad6eb5a8ef31dc18))
* **runner:** stream harness logs to the CLI ([405f201](https://github.com/dstoc/shunt/commit/405f20112781a442ff364cc2ad6e41b9328f46de))

## [0.4.8](https://github.com/dstoc/shunt/compare/v0.4.7...v0.4.8) (2026-12-11)


### Features

* **cli:** accept text or stdin for journal append ([#378](https://github.com/dstoc/shunt/issues/378)) ([4ab10f6](https://github.com/dstoc/shunt/commit/4ab10f69bfbd5b4ada146d69453c6c9cba970bcc))
* **cli:** let runs append to their journal ([#377](https://github.com/dstoc/shunt/issues/377)) ([ba81ffb](https://github.com/dstoc/shunt/commit/ba81ffb345142c11280a53c02446e67d58e5aff1))
* **cli:** standardize text and stdin inputs ([5175e0f](https://github.com/dstoc/shunt/commit/5175e0f6aa2483349bdf300011ba4ab04ee28968))
* include titles in issue queues ([#376](https://github.com/dstoc/shunt/issues/376)) ([63037d2](https://github.com/dstoc/shunt/commit/63037d28405e937e8b6f437ad91ec9e45b4e37bb))
* **mcp:** report adapter and upstream versions ([9ec7810](https://github.com/dstoc/shunt/commit/9ec781009aa47516549d4a97a7b6efd18efe9f48))


### Bug Fixes

* **runner:** replace the current run briefing ([#380](https://github.com/dstoc/shunt/issues/380)) ([3b725cb](https://github.com/dstoc/shunt/commit/3b725cb2adcbbac79d21c52958cba852aafba9c3))

## [0.4.7](https://github.com/dstoc/shunt/compare/v0.4.6...v0.4.7) (2026-12-10)


### Features

* consolidate integration issue editing permissions ([#366](https://github.com/dstoc/shunt/issues/366)) ([8b5a091](https://github.com/dstoc/shunt/commit/8b5a091f758f771e5d246df347f0b1cb05283f95))
* default ordinary CLI results to JSON ([#370](https://github.com/dstoc/shunt/issues/370)) ([fb28d1e](https://github.com/dstoc/shunt/commit/fb28d1e12fec57d2a1da0c82561ed852bf0db2cf))
* filter issue lists and resolve workflow selectors ([#373](https://github.com/dstoc/shunt/issues/373)) ([eb35301](https://github.com/dstoc/shunt/commit/eb3530155071e3d38f166097c13542ff29bd193d))
* let integrations choose an issue workflow ([#367](https://github.com/dstoc/shunt/issues/367)) ([c22d0f0](https://github.com/dstoc/shunt/commit/c22d0f01ec0f33defa597af0c584200de58ad734))
* list integration identities in an instance ([#368](https://github.com/dstoc/shunt/issues/368)) ([65428c5](https://github.com/dstoc/shunt/commit/65428c56746e099ddc30e53d162967bdc76395f4))
* return workflow names and issue status ([#371](https://github.com/dstoc/shunt/issues/371)) ([fb7e617](https://github.com/dstoc/shunt/commit/fb7e6170c5e1b63facb49667a5377417f1393358))

## [0.4.6](https://github.com/dstoc/shunt/compare/v0.4.5...v0.4.6) (2026-12-10)


### Bug Fixes

* allow comments on claimed issues ([#362](https://github.com/dstoc/shunt/issues/362)) ([63ceec2](https://github.com/dstoc/shunt/commit/63ceec233c02c4a9b168125e8a3fd1741d264820))
* inherit the executor environment and validate workspace paths in place ([4090b7b](https://github.com/dstoc/shunt/commit/4090b7be1493c26ad557eb6c920b69d4c5d147b0))
* release settled runner holds at startup ([540c12f](https://github.com/dstoc/shunt/commit/540c12f1091db2f5f56883ecefe1637a45d4ae8a))

## [0.4.5](https://github.com/dstoc/shunt/compare/v0.4.4...v0.4.5) (2026-12-10)


### Features

* log runner and MCP activity to stdout ([#360](https://github.com/dstoc/shunt/issues/360)) ([c00e14c](https://github.com/dstoc/shunt/commit/c00e14c963d3801a0c33c1b1c25732c3f5d76f22))


### Bug Fixes

* **runner:** back off failures before the first claim ([#359](https://github.com/dstoc/shunt/issues/359)) ([0f04c48](https://github.com/dstoc/shunt/commit/0f04c48c4ce4e614db041e3d9cf0a4ce86a8e056))

## [0.4.4](https://github.com/dstoc/shunt/compare/v0.4.3...v0.4.4) (2026-12-10)


### Features

* **cli:** honor standard HTTP proxy settings ([#357](https://github.com/dstoc/shunt/issues/357)) ([5f1bdb3](https://github.com/dstoc/shunt/commit/5f1bdb33fa25dd1a378ed5505c5ef4c9e700f32b))
* **mcp:** accept HTTPS Shunt upstream origins ([#358](https://github.com/dstoc/shunt/issues/358)) ([21038ec](https://github.com/dstoc/shunt/commit/21038ec812f28e8b8407aeea3dd1614efacfc2f4))
* **runner:** configure the run workspace parent ([#354](https://github.com/dstoc/shunt/issues/354)) ([1cd5009](https://github.com/dstoc/shunt/commit/1cd50092ced4b04c08ebfd01ec41010fdb558514))
* **runner:** honor the full configured executor prefix ([#356](https://github.com/dstoc/shunt/issues/356)) ([5c455fc](https://github.com/dstoc/shunt/commit/5c455fce3eae91ed26c3a56892d1d0ad860a73b0))

## [0.4.3](https://github.com/dstoc/shunt/compare/v0.4.2...v0.4.3) (2026-12-10)


### Features

* **cli:** add issue queue, settled runs, and proposal discovery ([#350](https://github.com/dstoc/shunt/issues/350)) ([46c7762](https://github.com/dstoc/shunt/commit/46c7762fb9b52b30c5dbad6adf48f96f5292bf7f))
* **issues:** make common write versions optional and support description edits ([#353](https://github.com/dstoc/shunt/issues/353)) ([1672722](https://github.com/dstoc/shunt/commit/1672722f4de076096d7c124fe1ce13107b6ab090))
* **mcp:** read issue artifact contents ([#352](https://github.com/dstoc/shunt/issues/352)) ([41076a7](https://github.com/dstoc/shunt/commit/41076a7ba5e453ee47a32d649a5a9303894d2954))

## [0.4.2](https://github.com/dstoc/shunt/compare/v0.4.1...v0.4.2) (2026-12-09)


### Features

* allow explicit remote Shunt API connections ([#329](https://github.com/dstoc/shunt/issues/329)) ([b1d2f77](https://github.com/dstoc/shunt/commit/b1d2f77d80a46ecf7dbdb8851ff3377b9a2c82f7))
* make CLI and MCP write request IDs optional ([42e4a18](https://github.com/dstoc/shunt/commit/42e4a18175d1f2c0b43c9347050724482a2797db))
* **mcp:** add project and issue comment reads ([#332](https://github.com/dstoc/shunt/issues/332)) ([dee3154](https://github.com/dstoc/shunt/commit/dee315409919dbf77e05d110bb5c4b26b094c31e))
* **mcp:** add scoped context and journal reads ([#339](https://github.com/dstoc/shunt/issues/339)) ([28a6545](https://github.com/dstoc/shunt/commit/28a6545be031a73441e0141b5cbc5b215abf451c))
* **mcp:** add scoped issue lifecycle actions ([#345](https://github.com/dstoc/shunt/issues/345)) ([ea868bc](https://github.com/dstoc/shunt/commit/ea868bc074dea1b0cdd677b23b243a89694285ca))
* **mcp:** add scoped issue triage writes ([#340](https://github.com/dstoc/shunt/issues/340)) ([af1c947](https://github.com/dstoc/shunt/commit/af1c94747d9d1e74e47bfda187d0614d9a2e282c))
* **mcp:** add scoped journal writes ([#341](https://github.com/dstoc/shunt/issues/341)) ([6b23077](https://github.com/dstoc/shunt/commit/6b230773da189f5c7255f669447c62c3a981a6c4))
* **mcp:** add scoped run and settled usage reads ([#336](https://github.com/dstoc/shunt/issues/336)) ([1f3768c](https://github.com/dstoc/shunt/commit/1f3768ce8dcc83c31e7c92bb8376c070a43e14be))
* **mcp:** add versioned artifact metadata reads ([#338](https://github.com/dstoc/shunt/issues/338)) ([26bb262](https://github.com/dstoc/shunt/commit/26bb2620d1a44ac2e09cb4f8b96ceefdf484dca7))
* **mcp:** attach routed inline artifacts ([#344](https://github.com/dstoc/shunt/issues/344)) ([5ab0955](https://github.com/dstoc/shunt/commit/5ab0955df012061aebc538ae0697300b882ced8c))
* **mcp:** deliver signed routed issue events ([#334](https://github.com/dstoc/shunt/issues/334)) ([6e47051](https://github.com/dstoc/shunt/commit/6e470517f6e1153ed563eb1cd5e15eda03909af5))
* **mcp:** deliver single-issue change events ([#337](https://github.com/dstoc/shunt/issues/337)) ([dadf6d8](https://github.com/dstoc/shunt/commit/dadf6d831fb7e9656e1eb38071c858fd4a7261aa))
* **mcp:** expose direct issue move ([#346](https://github.com/dstoc/shunt/issues/346)) ([1d9b070](https://github.com/dstoc/shunt/commit/1d9b0700d716564c4239d307d59443606f1be346))
* **mcp:** expose routed queue and workflow actions ([#333](https://github.com/dstoc/shunt/issues/333)) ([4faa943](https://github.com/dstoc/shunt/commit/4faa9439f0319de3a07977a4819bade4c50802e6))
* **mcp:** manage scoped issue relations ([#343](https://github.com/dstoc/shunt/issues/343)) ([0e3b8df](https://github.com/dstoc/shunt/commit/0e3b8dfc2adb2e33d4535915a0fc7648b86072e5))
* **mcp:** manage scoped project context ([#342](https://github.com/dstoc/shunt/issues/342)) ([fd63409](https://github.com/dstoc/shunt/commit/fd63409e9db577513fd9c40761f8ab795b1380c5))
* **mcp:** manage workflows and routing policy ([#335](https://github.com/dstoc/shunt/issues/335)) ([b2fc3b5](https://github.com/dstoc/shunt/commit/b2fc3b569c7dacb017537836ce43ef70667da9b7))

## [0.4.1](https://github.com/dstoc/shunt/compare/v0.4.0...v0.4.1) (2026-12-09)


### Features

* support file-mounted credentials ([#327](https://github.com/dstoc/shunt/issues/327)) ([a314450](https://github.com/dstoc/shunt/commit/a314450f3f66b0b59a579ccb091e12741ce70b6c))

## [0.4.0](https://github.com/dstoc/shunt/compare/v0.3.0...v0.4.0) (2026-12-09)


### ⚠ BREAKING CHANGES

* **integration:** delegate issue relations and parking ([#315](https://github.com/dstoc/shunt/issues/315))
* **integration:** delegate instance workflows and routing ([#313](https://github.com/dstoc/shunt/issues/313))
* **integration:** grant scoped project, issue, and artifact reads ([#311](https://github.com/dstoc/shunt/issues/311))
* **context:** remove duplicate launch guidance ([#306](https://github.com/dstoc/shunt/issues/306))
* **cli:** flatten workflow commands and add workflow list ([#307](https://github.com/dstoc/shunt/issues/307))
* **routing:** use a fresh schema 81 database.

### Features

* add a built-in Shunt run briefing ([#323](https://github.com/dstoc/shunt/issues/323)) ([48ef97e](https://github.com/dstoc/shunt/commit/48ef97ecd986842c17a9f8f80bb9abbf43f93147))
* allow integrations to comment on routed issues ([#308](https://github.com/dstoc/shunt/issues/308)) ([f11e1b0](https://github.com/dstoc/shunt/commit/f11e1b08084d320ab7f4b89bf489eb38614069db))
* **cli:** flatten workflow commands and add workflow list ([#307](https://github.com/dstoc/shunt/issues/307)) ([a95c456](https://github.com/dstoc/shunt/commit/a95c4566b7ff1db260c4b8ac3c98cc1d549e5a03))
* **cli:** show the live journal with a run key ([#305](https://github.com/dstoc/shunt/issues/305)) ([b222e47](https://github.com/dstoc/shunt/commit/b222e47cb80d092a7a46cc3f55f000afd9a546bb))
* **integration:** allow scoped issue title and label edits ([#312](https://github.com/dstoc/shunt/issues/312)) ([450217e](https://github.com/dstoc/shunt/commit/450217e9ecba8541b86bfa68e6c3bd92781fccf1))
* **integration:** attach routed artifacts ([#316](https://github.com/dstoc/shunt/issues/316)) ([8c7edbd](https://github.com/dstoc/shunt/commit/8c7edbd9f5ded4e06d26a47ba248255d8c8a6eca))
* **integration:** delegate instance workflows and routing ([#313](https://github.com/dstoc/shunt/issues/313)) ([c2985c0](https://github.com/dstoc/shunt/commit/c2985c0edb58ec504b3334aca38b529313a61b30))
* **integration:** delegate issue relations and parking ([#315](https://github.com/dstoc/shunt/issues/315)) ([e0c88bf](https://github.com/dstoc/shunt/commit/e0c88bfaa00dadab6ddcda5538723209e4969ec6))
* **integration:** expose scoped run metadata and numeric usage ([#317](https://github.com/dstoc/shunt/issues/317)) ([037abf1](https://github.com/dstoc/shunt/commit/037abf1543cfe7c35144366834b16a7db689f163))
* **integration:** grant scoped project, issue, and artifact reads ([#311](https://github.com/dstoc/shunt/issues/311)) ([f10efbc](https://github.com/dstoc/shunt/commit/f10efbc6c957795b3659cad146ca1cdc0c8c9c2f))
* **integration:** read scoped context and journals ([#314](https://github.com/dstoc/shunt/issues/314)) ([7ace65e](https://github.com/dstoc/shunt/commit/7ace65e012c14d4c347f7dffd1cbc88141b055a9))
* **integration:** watch scoped issue changes ([#318](https://github.com/dstoc/shunt/issues/318)) ([f3c1532](https://github.com/dstoc/shunt/commit/f3c153218980f9d26f69d3affe9ecadeca27c4ab))
* **issue:** allow direct moves across lifecycle states ([#310](https://github.com/dstoc/shunt/issues/310)) ([5f16127](https://github.com/dstoc/shunt/commit/5f16127fe63cf80ec1c18112cc398f834af9e8a9))
* **mcp:** add a private Shunt integration adapter ([#319](https://github.com/dstoc/shunt/issues/319)) ([35c8941](https://github.com/dstoc/shunt/commit/35c89416f74304887d688991548a114e8d48d885))
* **release:** distribute the Shunt server as a versioned container ([#321](https://github.com/dstoc/shunt/issues/321)) ([671a8e8](https://github.com/dstoc/shunt/commit/671a8e830f2bb526a50612cb3d47d1367c2de53b))
* **routing:** route and pace agent launches by model and effort ([897bd16](https://github.com/dstoc/shunt/commit/897bd16b74015791960f5e2855ed28f94b5113a3))


### Bug Fixes

* **cli:** resolve instance scope before making requests ([#302](https://github.com/dstoc/shunt/issues/302)) ([75a730a](https://github.com/dstoc/shunt/commit/75a730ad1b6bb7a10a718f567aaa6b458b29d691))
* scope integration issue watch to the selected project ([#309](https://github.com/dstoc/shunt/issues/309)) ([b8c8a33](https://github.com/dstoc/shunt/commit/b8c8a33ef441df5efe5d177a5599bb72b5733245))


### Code Refactoring

* **context:** remove duplicate launch guidance ([#306](https://github.com/dstoc/shunt/issues/306)) ([993252d](https://github.com/dstoc/shunt/commit/993252deac1044f1d2796d0e3541f68b5fed998a))
* **routing:** remove project agent-pair settings ([449e914](https://github.com/dstoc/shunt/commit/449e914d0e3634e47afe360b3e6018bbadefd2ab))

## [0.3.0](https://github.com/dstoc/shunt/compare/v0.2.3...v0.3.0) (2026-12-07)


### ⚠ BREAKING CHANGES

* **issue:** add titles and descriptions ([#240](https://github.com/dstoc/shunt/issues/240))
* **issue:** simplify issue creation ([#239](https://github.com/dstoc/shunt/issues/239))

### Features

* add shared membership and personal runner consent ([#259](https://github.com/dstoc/shunt/issues/259)) ([cfeaddc](https://github.com/dstoc/shunt/commit/cfeaddce30223ac8cd04d1c7d0171aeac957e65d))
* **agent:** preserve launch harness and runner attribution ([#295](https://github.com/dstoc/shunt/issues/295)) ([ee65156](https://github.com/dstoc/shunt/commit/ee6515624fabf9f7018bd898df8c0a3adb17d703))
* **api:** read issues by project and number ([#246](https://github.com/dstoc/shunt/issues/246)) ([9857986](https://github.com/dstoc/shunt/commit/98579866dcddee91017867443071c38d6939cbde))
* **artifact:** unify issue artifact commands and number versions ([#244](https://github.com/dstoc/shunt/issues/244)) ([7aeb743](https://github.com/dstoc/shunt/commit/7aeb743cdd959ec00f103cbd693c5f31123fa3c7))
* authorize scoped external direct moves ([#264](https://github.com/dstoc/shunt/issues/264)) ([b28f8da](https://github.com/dstoc/shunt/commit/b28f8dadec4f53178a7fafc82e6370672dda89b1))
* grant integrations project context and journal access ([#275](https://github.com/dstoc/shunt/issues/275)) ([735c4fc](https://github.com/dstoc/shunt/commit/735c4fcfc704cd7d5f2ab51aeb1dc64aae176f3f))
* grant scoped integration issue creation ([#268](https://github.com/dstoc/shunt/issues/268)) ([25ff725](https://github.com/dstoc/shunt/commit/25ff725988d01e6db4faae82d91f7264436b1b41))
* grant scoped integration proposal review ([#271](https://github.com/dstoc/shunt/issues/271)) ([1633ebb](https://github.com/dstoc/shunt/commit/1633ebbeb98c53c679fa32b5cda2025ce9e3e22e))
* host multiple Shunt instances in one local deployment ([#274](https://github.com/dstoc/shunt/issues/274)) ([90acee8](https://github.com/dstoc/shunt/commit/90acee868dfea4c83b4b822c3ddcc65369a4be9f))
* **issue:** add titles and descriptions ([#240](https://github.com/dstoc/shunt/issues/240)) ([ba1d23e](https://github.com/dstoc/shunt/commit/ba1d23e142a94209a527a0cfe8345ce46c16dd8f))
* **issue:** choose a workflow at creation ([#279](https://github.com/dstoc/shunt/issues/279)) ([0457ea9](https://github.com/dstoc/shunt/commit/0457ea99da6bbd16e900d225fbe2e3b1d71e6292))
* **issue:** enable human-routed workflow actions ([#281](https://github.com/dstoc/shunt/issues/281)) ([b9a95fc](https://github.com/dstoc/shunt/commit/b9a95fc830fc6c1f2327645411b46f929baa3e43))
* **issue:** let authors edit comments with history ([#286](https://github.com/dstoc/shunt/issues/286)) ([a0ebf0a](https://github.com/dstoc/shunt/commit/a0ebf0a4d45d9a56af6ed77b597e86e9d7713e89))
* **issue:** manage labels for routing ([#285](https://github.com/dstoc/shunt/issues/285)) ([6fb9891](https://github.com/dstoc/shunt/commit/6fb9891ebc957418b34aaa28ee4593f8e9049a1a))
* **issue:** park issues manually ([#237](https://github.com/dstoc/shunt/issues/237)) ([5a78c2c](https://github.com/dstoc/shunt/commit/5a78c2c9ef3a1645a576cd4c65ea75d51b3fadc1))
* **issue:** reopen terminal issues in selected projects ([#288](https://github.com/dstoc/shunt/issues/288)) ([c430d57](https://github.com/dstoc/shunt/commit/c430d57b37434c54a172fc831ff5aa05c307e294))
* **issue:** show effective status and routing ([#283](https://github.com/dstoc/shunt/issues/283)) ([e9323f9](https://github.com/dstoc/shunt/commit/e9323f99c98c8c389f1fe753bb3c3b5b3d4e9a3a))
* **issue:** show routed integrations current PR evidence ([#289](https://github.com/dstoc/shunt/issues/289)) ([0db1ed5](https://github.com/dstoc/shunt/commit/0db1ed515e4982e4a990256a4db354032ab6351c))
* **issue:** simplify issue creation ([#239](https://github.com/dstoc/shunt/issues/239)) ([5af9ff7](https://github.com/dstoc/shunt/commit/5af9ff731ed49c97b6c29fe4cc9d71d1207a2373))
* **issue:** transition scoped integration issues from the CLI ([#292](https://github.com/dstoc/shunt/issues/292)) ([04486ca](https://github.com/dstoc/shunt/commit/04486caf85955fe8b7f167222cb0efad616c3c30))
* **issue:** watch a single issue from an admitted run ([#284](https://github.com/dstoc/shunt/issues/284)) ([884cad9](https://github.com/dstoc/shunt/commit/884cad92a11a6b85a2fb4e937ae7e1cba859da1c))
* **issue:** watch selected project issues as a member ([890dc3e](https://github.com/dstoc/shunt/commit/890dc3ebbbb1148339fd7d53bb7ed64e6139bb95))
* list accessible Shunt instances ([#276](https://github.com/dstoc/shunt/issues/276)) ([b491035](https://github.com/dstoc/shunt/commit/b491035d67884ba274897eaeb3b15e967d1d3c75))
* manage named member credentials ([#261](https://github.com/dstoc/shunt/issues/261)) ([019b145](https://github.com/dstoc/shunt/commit/019b145bb6df4eb648f884e8b8effc0cd719a65b))
* record private runner activity ([#267](https://github.com/dstoc/shunt/issues/267)) ([dedd19b](https://github.com/dstoc/shunt/commit/dedd19bdc7516b676334f28d7211f0666199e2b3))
* rotate and revoke runner credentials ([#260](https://github.com/dstoc/shunt/issues/260)) ([37c3634](https://github.com/dstoc/shunt/commit/37c36346be92e70a63faaa7f7b7c5b20aae3655b))
* **runner:** configure harness profiles and executor wrappers ([c187293](https://github.com/dstoc/shunt/commit/c1872937a8f0ce62b7d5f6bfd34dacc174ca362c))
* **runner:** honor reported launch backoff ([#294](https://github.com/dstoc/shunt/issues/294)) ([7926a51](https://github.com/dstoc/shunt/commit/7926a51e0de0900016781c304de90a00ba9210de))
* **runner:** register a named runner ([#249](https://github.com/dstoc/shunt/issues/249)) ([73881b6](https://github.com/dstoc/shunt/commit/73881b6b195dbb980c7b0897d29a7586ec4b92ef))
* **runner:** show active launch cooldown ([#296](https://github.com/dstoc/shunt/issues/296)) ([37a31b7](https://github.com/dstoc/shunt/commit/37a31b73eb978f70a66ab2c2c065603ff3c9b332))
* **runner:** supervise multiple local agent profiles ([#257](https://github.com/dstoc/shunt/issues/257)) ([0ba14ea](https://github.com/dstoc/shunt/commit/0ba14ea92118178019edd1a7fc96321bdaba9690))
* **runner:** support independent registered runners ([#258](https://github.com/dstoc/shunt/issues/258)) ([5bd31f2](https://github.com/dstoc/shunt/commit/5bd31f2851b7a8bd3d3f1ae956360ec601d022b6))
* scope journal administration to projects ([#272](https://github.com/dstoc/shunt/issues/272)) ([b1f6aea](https://github.com/dstoc/shunt/commit/b1f6aeacf6eefaa9150d3b85b3afb77d11600250))
* support named integration actors with scoped grants ([#262](https://github.com/dstoc/shunt/issues/262)) ([e756db9](https://github.com/dstoc/shunt/commit/e756db9a98b083a7a184d4ffe6e9bd4f8b4eb3c4))


### Bug Fixes

* **cli:** accept project issue references in run commands ([#241](https://github.com/dstoc/shunt/issues/241)) ([db1a62a](https://github.com/dstoc/shunt/commit/db1a62a1aa09bcc563475d2eb4310973a46a4dd9))

## [0.2.3](https://github.com/dstoc/shunt/compare/v0.2.2...v0.2.3) (2026-12-06)


### Features

* **agent:** list active runs ([#233](https://github.com/dstoc/shunt/issues/233)) ([bba1919](https://github.com/dstoc/shunt/commit/bba1919b418588b9f7621a1fbb7924aa28e201f0))
* **agents:** simplify queue and claim candidates ([#192](https://github.com/dstoc/shunt/issues/192)) ([eb6d145](https://github.com/dstoc/shunt/commit/eb6d1453fe1cd4f5ed507f923cea84d6ba2326fc))
* **artifacts:** allow live claims to publish file evidence ([#205](https://github.com/dstoc/shunt/issues/205)) ([89dcef2](https://github.com/dstoc/shunt/commit/89dcef24d2790d2026e0ae0a2470114879f35ee3))
* **artifacts:** publish typed workflow evidence ([#232](https://github.com/dstoc/shunt/issues/232)) ([195fa4d](https://github.com/dstoc/shunt/commit/195fa4d5babd6fc636a3e8cb1d7f0d2936137250))
* **artifacts:** qualify folder read paths by project ([#224](https://github.com/dstoc/shunt/issues/224)) ([33eb9ba](https://github.com/dstoc/shunt/commit/33eb9ba2e2a7d30ed002b88d9e0e303f00c5c753))
* **artifacts:** qualify folder uploads by project ([#225](https://github.com/dstoc/shunt/issues/225)) ([4eed826](https://github.com/dstoc/shunt/commit/4eed8264e2b1735cd4699549e51e3cedd25b344e))
* **artifacts:** qualify owner file metadata reads ([#215](https://github.com/dstoc/shunt/issues/215)) ([a4dc6d5](https://github.com/dstoc/shunt/commit/a4dc6d526aaacec313dff310ac3284da76cb2751))
* **artifacts:** qualify owner file reaffirmation ([#217](https://github.com/dstoc/shunt/issues/217)) ([430b15c](https://github.com/dstoc/shunt/commit/430b15c3bb2e035e6ab8da82813836432739c606))
* **artifacts:** scope file downloads by name to the selected project ([#216](https://github.com/dstoc/shunt/issues/216)) ([27806c2](https://github.com/dstoc/shunt/commit/27806c276338866f1769271dffe8a318ea7163d0))
* **artifacts:** support folder evidence across projects ([#229](https://github.com/dstoc/shunt/issues/229)) ([1914193](https://github.com/dstoc/shunt/commit/1914193a414cc553d798e87466dff68e2f977951))
* **auth:** manage integration project grants ([#228](https://github.com/dstoc/shunt/issues/228)) ([ce9915d](https://github.com/dstoc/shunt/commit/ce9915d034b5a74291d95a779154476761a2c37e))
* **auth:** scope integration activity and transitions by project ([#182](https://github.com/dstoc/shunt/issues/182)) ([9906f61](https://github.com/dstoc/shunt/commit/9906f61f34c6a2a24e57c684845d3c9d1cc67ac1))
* **cli:** create quarantined issues from agent claims ([279abd6](https://github.com/dstoc/shunt/commit/279abd644f40eec5fbb82efae52833c33436f958))
* **cli:** expose project-scoped issue reads to runs ([e506926](https://github.com/dstoc/shunt/commit/e50692615c75d6bc78e90d7a6f6cf7d2be57063e))
* **cli:** select owner projects with SHUNT_PROJECT ([#211](https://github.com/dstoc/shunt/issues/211)) ([bde2fdc](https://github.com/dstoc/shunt/commit/bde2fdcecadca71c9f7815aab25c5c2809a41999))
* **cli:** share issue actions across credentials ([2f44047](https://github.com/dstoc/shunt/commit/2f44047fe1b8ba49a2fd5cabbf52f079bfac3393))
* **cli:** unify issue commands for agents and integrations ([fbd80a4](https://github.com/dstoc/shunt/commit/fbd80a46a580dd1953baddd70ff3e57592a503e7))
* **comments:** support owner-qualified issue references ([#214](https://github.com/dstoc/shunt/issues/214)) ([cfe6715](https://github.com/dstoc/shunt/commit/cfe6715abc280d5a1bcc4867593a86a26f96043a))
* **integration:** manage the configured key lifecycle ([#236](https://github.com/dstoc/shunt/issues/236)) ([dfd6513](https://github.com/dstoc/shunt/commit/dfd651367ec1161470b71baf3c1afb0964b83acb))
* **issue:** list a run's outstanding claims ([#235](https://github.com/dstoc/shunt/issues/235)) ([79ca6b5](https://github.com/dstoc/shunt/commit/79ca6b53ffdc9b3b1b89fe20af357971e354559c))
* **issues:** allow claim-scoped duplicate edits ([6d64ace](https://github.com/dstoc/shunt/commit/6d64acea00ab115e8c03c74b386728af0e9aa485))
* **issues:** qualify duplicate edits by project ([#226](https://github.com/dstoc/shunt/issues/226)) ([fe75001](https://github.com/dstoc/shunt/commit/fe75001f0b1ba06b40a19671e2b1afc6f04e6a83))
* **issues:** scope claim revocation to the selected project ([#223](https://github.com/dstoc/shunt/issues/223)) ([de02403](https://github.com/dstoc/shunt/commit/de02403d2a78eb10fac77113cd1fa7bd11d419a4))
* **issues:** scope run history to the selected project ([99b9968](https://github.com/dstoc/shunt/commit/99b9968f47c46319a1a399cca3f91e1a09bbb153))
* **issues:** support project-qualified owner moves ([ce28194](https://github.com/dstoc/shunt/commit/ce28194c87cac705e797a638ff91bbd44fcf18e9))
* **issues:** support project-qualified owner resume ([19d3822](https://github.com/dstoc/shunt/commit/19d38229681413d45bea3fc3ef80c87b366b6897))
* **runner:** pause and resume pickup ([#234](https://github.com/dstoc/shunt/issues/234)) ([f6967b9](https://github.com/dstoc/shunt/commit/f6967b93ba6d3002b4dbfdfb62df9e38ecd248dc))
* **runner:** prepare zero or more context repositories ([#231](https://github.com/dstoc/shunt/issues/231)) ([fdcf39e](https://github.com/dstoc/shunt/commit/fdcf39eee895142f67f9fc4c9d625ec9618b8af2))
* **usage:** scope issue run usage to the selected project ([c68601d](https://github.com/dstoc/shunt/commit/c68601dac1e97582351a234711a024661d78a25a))

## [0.2.2](https://github.com/dstoc/shunt/compare/v0.2.1...v0.2.2) (2026-12-05)


### Features

* **cli:** use typed API keys for contextual help ([26558da](https://github.com/dstoc/shunt/commit/26558da756ef6ff7d7eeea09c2c589d2e5f38747))


### Bug Fixes

* **cli:** describe commands missing help summaries ([3eb9d5b](https://github.com/dstoc/shunt/commit/3eb9d5b776ed6d7dd4fda21d6351463380fd1f87))

## [0.2.1](https://github.com/dstoc/shunt/compare/v0.2.0...v0.2.1) (2026-12-05)


### Features

* **agents:** configure project state agent pairs ([#163](https://github.com/dstoc/shunt/issues/163)) ([008cc4b](https://github.com/dstoc/shunt/commit/008cc4b4aff25a517adc7d5424f277cde54cce91))
* **agents:** enable explicit pickup across local projects ([#156](https://github.com/dstoc/shunt/issues/156)) ([f9ad96d](https://github.com/dstoc/shunt/commit/f9ad96df463dddb85e7f503dd912031257011de4))
* **agents:** expose the project ID in owner run history ([844f7ae](https://github.com/dstoc/shunt/commit/844f7ae59695f38a4ede12a15779eb8be1127cc0))
* **agents:** use pinned local repository context for launches ([f11719d](https://github.com/dstoc/shunt/commit/f11719d6d9bb02a08350c2ce74e302247768ffc8))
* **artifacts:** allow owners to reaffirm current evidence ([#96](https://github.com/dstoc/shunt/issues/96)) ([3ad2e74](https://github.com/dstoc/shunt/commit/3ad2e74778914f125fb931c317555eeb51f3363a))
* **artifacts:** download exact file evidence by project ([#181](https://github.com/dstoc/shunt/issues/181)) ([d339efa](https://github.com/dstoc/shunt/commit/d339eface6a7ab2d0dfa3b7eb272e58787c99440))
* **artifacts:** evaluate workflow artifact gates ([#88](https://github.com/dstoc/shunt/issues/88)) ([8c8eed3](https://github.com/dstoc/shunt/commit/8c8eed3e7af2ff22031b4accb13d0e10e024bb2d))
* **artifacts:** scope owner file upload by project ([#179](https://github.com/dstoc/shunt/issues/179)) ([39311c1](https://github.com/dstoc/shunt/commit/39311c1c83eddaadb7de467c44ff5a6f8f9fd059))
* **cli:** download immutable folder snapshots ([#169](https://github.com/dstoc/shunt/issues/169)) ([f521920](https://github.com/dstoc/shunt/commit/f52192083de80ba32bf6115aa9207a76422d1f04))
* **cli:** manage project state agent pairs ([#165](https://github.com/dstoc/shunt/issues/165)) ([cc9d326](https://github.com/dstoc/shunt/commit/cc9d326b87a04ee681b79ba83a16f58ee1c75322))
* **cli:** resolve exact owner project names ([d92cd28](https://github.com/dstoc/shunt/commit/d92cd28439fb5099efaf3b0ab511f8195a05061c))
* **cli:** resolve project-qualified issue references ([a86066e](https://github.com/dstoc/shunt/commit/a86066ef148431a78f4d463ff3e93b4ab3c3a5a4))
* **cli:** support admitted agent issue reads and comments ([#108](https://github.com/dstoc/shunt/issues/108)) ([2fffbb2](https://github.com/dstoc/shunt/commit/2fffbb2119d408d94a778c996ff578ce6cdcdcda))
* **cli:** upload immutable folder snapshots ([#170](https://github.com/dstoc/shunt/issues/170)) ([5713f10](https://github.com/dstoc/shunt/commit/5713f1022055dd7232096bd7efb1443204e449d6))
* **context:** add scoped launch context and live journals ([#89](https://github.com/dstoc/shunt/issues/89)) ([99525c8](https://github.com/dstoc/shunt/commit/99525c8252defdaa7d6d53933781605b931eed2d))
* **context:** scope owner controls to the selected project ([5822736](https://github.com/dstoc/shunt/commit/5822736a15a84f1b9bbeff2b396c470743ca5c51))
* cut over to state agents and issue claims ([#90](https://github.com/dstoc/shunt/issues/90)) ([00ace3f](https://github.com/dstoc/shunt/commit/00ace3f77bbe8053b6cbb10e323a382e18f9186d))
* define issue status and claim settlement rules ([#84](https://github.com/dstoc/shunt/issues/84)) ([2329f28](https://github.com/dstoc/shunt/commit/2329f282a6f45300e1e504573ba1d8c8f9be2c23))
* enforce multiple artifact gates atomically ([#95](https://github.com/dstoc/shunt/issues/95)) ([690caab](https://github.com/dstoc/shunt/commit/690caab0d26765475d1860035a1896d04b771502))
* fence claim actions and add restricted workflow editing ([#92](https://github.com/dstoc/shunt/issues/92)) ([b4aa1b4](https://github.com/dstoc/shunt/commit/b4aa1b4abcd1f061a2b2514ebb06a67362f9ab3e))
* **issue:** allow direct owner moves between active states ([#93](https://github.com/dstoc/shunt/issues/93)) ([7aadb0e](https://github.com/dstoc/shunt/commit/7aadb0efac4892b4e79416c456237e7607039965))
* **issues:** add owner backlog activation by project ([#178](https://github.com/dstoc/shunt/issues/178)) ([af8bf5a](https://github.com/dstoc/shunt/commit/af8bf5afe1a4dc61470dd9622fc35f4e61b95366))
* **issues:** create issues through a project-scoped collection ([d78fdf9](https://github.com/dstoc/shunt/commit/d78fdf9aa103ac5754bd65c2eff1777ae35c47fd))
* **issues:** grant admitted agents scoped reads and comments ([#105](https://github.com/dstoc/shunt/issues/105)) ([4fe5ee2](https://github.com/dstoc/shunt/commit/4fe5ee20990f37a22f6d599ca70c6eeca0b5a9e6))
* **issues:** scope issue numbering and cursors to a project ([ffe9803](https://github.com/dstoc/shunt/commit/ffe98032049b3941f4a439befb2fac49bf4edbfe))
* **issues:** scope owner proposal decisions by project ([#177](https://github.com/dstoc/shunt/issues/177)) ([9b86caf](https://github.com/dstoc/shunt/commit/9b86caf715531c4888093f617e6aa05e45ec6e26))
* **issues:** select a project for issue lists ([3009f69](https://github.com/dstoc/shunt/commit/3009f69d5d5adb90f9ff0252af3d0ac5a9bb6be7))
* **issues:** support cross-project blockers and agent handoff ([#172](https://github.com/dstoc/shunt/issues/172)) ([883ea33](https://github.com/dstoc/shunt/commit/883ea3310dcc30cf5edfed61c884b3d4945eba9d))
* let the owner maintain context and journals ([#91](https://github.com/dstoc/shunt/issues/91)) ([64bd525](https://github.com/dstoc/shunt/commit/64bd5258ab48c1024f0a3eb51f0f360ba001cb70))
* **policy:** evaluate typed routing destinations ([#87](https://github.com/dstoc/shunt/issues/87)) ([fa5c2a0](https://github.com/dstoc/shunt/commit/fa5c2a0319aab6ff7f45cba051a8da7af0d0a378))
* **project:** archive paused projects after verified stop ([#164](https://github.com/dstoc/shunt/issues/164)) ([4369394](https://github.com/dstoc/shunt/commit/4369394088af0091681a9743bc6296ffc7d4150c))
* **projects:** configure the default workflow for new issues ([2e22e29](https://github.com/dstoc/shunt/commit/2e22e29817619edd74705de6461e333ffda311fd))
* **projects:** enable owner-managed projects with held restore ([8bf2e68](https://github.com/dstoc/shunt/commit/8bf2e689a5d0e2813e8e06099aaab661ec5a8157))
* **projects:** scope default workflow changes to the selected project ([11649a2](https://github.com/dstoc/shunt/commit/11649a26a402ac168656ed15e4e14222b0302939))
* **projects:** scope owner pickup controls to the selected project ([2fb4cb3](https://github.com/dstoc/shunt/commit/2fb4cb33702ca9f8de899761ecc1303e540e7d5d))
* **runner:** declare locally enabled agents ([9076c7f](https://github.com/dstoc/shunt/commit/9076c7f09adbcc896d335db4c3ea055b08a37d2d))
* **runners:** carry project identity in availability offers ([fcdde64](https://github.com/dstoc/shunt/commit/fcdde6486c1832e24bbe79697d1369cfc958e7fa))
* **storage:** create project records with their initial workflow history ([aee153c](https://github.com/dstoc/shunt/commit/aee153c1c9654b1294a6335cd1d714679de0810a))
* **usage:** export settled runs by project ([#173](https://github.com/dstoc/shunt/issues/173)) ([ff9d2bb](https://github.com/dstoc/shunt/commit/ff9d2bb73c08eb227158da57baeb55ab7d8320be))
* **workflow:** define the shared workflow graph contract ([#85](https://github.com/dstoc/shunt/issues/85)) ([c44ae24](https://github.com/dstoc/shunt/commit/c44ae24a9863570c77ef6e98f2992db26e1df8d9))
* **workflows:** create shared workflow definitions on a running server ([6ee31d1](https://github.com/dstoc/shunt/commit/6ee31d176144d01facad349734a02bab322c4cc0))
* **workflows:** remove unreferenced noninitial states ([#161](https://github.com/dstoc/shunt/issues/161)) ([e984a62](https://github.com/dstoc/shunt/commit/e984a62cf451740dffde372e3e9a4b945f1db9aa))
* **workflows:** retire unused workflow definitions ([#167](https://github.com/dstoc/shunt/issues/167)) ([c8cea7d](https://github.com/dstoc/shunt/commit/c8cea7d64e88acbbf113e1395b6e70ee72833608))


### Bug Fixes

* **activity:** scope actor queue projections to the configured project ([889e3ad](https://github.com/dstoc/shunt/commit/889e3adcfffdb7ee03e845ce8c108426065450d9))
* **activity:** scope issue subscriptions to the configured project ([97ed5d9](https://github.com/dstoc/shunt/commit/97ed5d960248937b2173ace40dd2ea2a1b948bc5))
* **agents:** freeze sibling repositories at admission ([eb27b0f](https://github.com/dstoc/shunt/commit/eb27b0f92f2840b1417cd7fff4f7e970db53bd8c))
* **agents:** resolve repository admission outside the store lock ([5c6e854](https://github.com/dstoc/shunt/commit/5c6e8549d9fbd829f3b75aa402fbb806d5805373))
* **agents:** scope pickup pause checks to the work project ([7a61836](https://github.com/dstoc/shunt/commit/7a61836b7f576524d4079f571929e450db9a824a))
* **artifacts:** scope owner evidence reads to the configured project ([d540f79](https://github.com/dstoc/shunt/commit/d540f793730e9c5233be0280ee27fa741f4bd058))
* **artifacts:** scope owner evidence writes to their project ([2f16420](https://github.com/dstoc/shunt/commit/2f16420ebf3998ba2300b26d40d1d454d838cacf))
* **backup:** verify claim and proposal ownership ([75bb084](https://github.com/dstoc/shunt/commit/75bb084a2682af6b49a91f444792d70e221b82cb))
* **cli:** qualify sibling project issue list references ([#159](https://github.com/dstoc/shunt/issues/159)) ([d2adb2e](https://github.com/dstoc/shunt/commit/d2adb2ed247b97843ed805c57854cd4e6bdadd05))
* **context:** scope owner records to the configured project ([eb92878](https://github.com/dstoc/shunt/commit/eb92878b66c8df846f08d75f8595d54916dd6e8e))
* **issues:** scope blocker and duplicate writes to their project ([4c783ee](https://github.com/dstoc/shunt/commit/4c783ee1298b4103c45b8cb7c8f011f244ee24b1))
* **issues:** scope direct move and parked resume to their project ([61cc5bb](https://github.com/dstoc/shunt/commit/61cc5bbff7537b5d84f0e3d7250a26366e59f5c2))
* **issues:** scope owner comments to their project ([1e23685](https://github.com/dstoc/shunt/commit/1e23685c838db47aa11c1578ca065311f9da39de))
* **issues:** scope owner issue detail to its project ([4efcfa3](https://github.com/dstoc/shunt/commit/4efcfa34fb3aa95d4f5a166467d156bf4593bfdc))
* **issues:** scope owner proposal review and claim revoke ([075d94b](https://github.com/dstoc/shunt/commit/075d94be105659334a1201aad77383c509ff65ed))
* **issues:** scope owner task edits to their project ([6d0ddf4](https://github.com/dstoc/shunt/commit/6d0ddf4acc6f55f4890b3d6a09f0f1396196cf5f))
* **journals:** bind history cursors to their project and state ([4552e96](https://github.com/dstoc/shunt/commit/4552e96787af295e12087e1d7a3a7ca1a40853b4))
* record and verify project creation history ([a962e29](https://github.com/dstoc/shunt/commit/a962e29626e414e1ad7ddc7102ab7561ba8bca53))
* **routing:** advance sibling scans past held actor routes ([edd09af](https://github.com/dstoc/shunt/commit/edd09afefd77ee7ec8ae192e3f422adb0b88818f))
* **runner:** bind registration replay and claims to the run project ([a9c5da7](https://github.com/dstoc/shunt/commit/a9c5da7f0265a4542a05fbe69065a41009be0395))
* **storage:** scope lifecycle history to project records ([7508e2a](https://github.com/dstoc/shunt/commit/7508e2afc2eebfa3b9e4b48e50b8398c59374703))
* **storage:** scope pickup pause history to each project ([5834c17](https://github.com/dstoc/shunt/commit/5834c171df1442d61219c9d7830ef231b7f33a7f))
* **storage:** verify default-workflow history per project ([d3c6e8a](https://github.com/dstoc/shunt/commit/d3c6e8a1aedcdffcec8ed8e3bbd902b30d58ab09))
* **usage:** scope settled run export to its project ([0d16e7e](https://github.com/dstoc/shunt/commit/0d16e7ea5a6f1d485d5f62b746fcc4c41f08ce35))
* **workflow:** scope issue inspection and actions to their project ([661c7db](https://github.com/dstoc/shunt/commit/661c7db0a7808f96d810bedade37642bd85963a5))
* **workflows:** preserve historical state UUID ownership ([#160](https://github.com/dstoc/shunt/issues/160)) ([08850f9](https://github.com/dstoc/shunt/commit/08850f9378deeffde8dc120ad3a723e160db73bf))


### Performance Improvements

* **runner:** bound the fast path for availability offers ([6a83330](https://github.com/dstoc/shunt/commit/6a83330315a0dd61f48c0663dbb755a1ad9d22fc))
* **runner:** seek the first eligible offer per tuple ([565f09c](https://github.com/dstoc/shunt/commit/565f09c23f37bdb97213db08df06b4d9c6372144))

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
