# 字段引用装配（{field_name}）五方案 Oracle 评审报告

- 评审日期：2026-12-17
- 评审对象：dev_docs/field-interpolation/proposal-1.md ~ proposal-5.md（已完整阅读）
- 需求原文：dev_docs/field-interpolation/_brief.md
- 核验方式：对照真实代码抽查关键路径（下表），非仅凭方案文本判断

## 0. 代码核验依据（关键事实，均已逐一确认）

| # | 事实 | 位置 |
|---|---|---|
| F1 | `valid_key_name` = `[A-Za-z0-9._-]{1,128}`，禁 `/`、`:`、`@`、空白 | server/crates/dsh-core/src/validator.rs:73 |
| F2 | KV 布局 `p/{pid}/b/{branch}/v/{no}/snap`、`/diff`、`gray-snap/{seq}`；分支子树前缀 `p/{pid}/b/{branch}/` | server/crates/dsh-core/src/keys.rs:39-98 |
| F3 | `materialize_resolved`：草稿即完整值源（"非 secret 仍以草稿为完整快照"），secret 留空沿用旧密文，共享绑定物化，errs 收集后按 policy 判定 | server/crates/dsh-core/src/state.rs:2014-2108 |
| F4 | `apply()` 失败即丢弃 pending_ops（"命令失败无部分生效"） | state.rs:apply 入口 |
| F5 | `apply_shared_publish` 逐 usage 调 `cascade_to_branch`（每 (p,b,g,k) 一个新版本=版本风暴）；`policy` 参数目前被忽略（`_policy`）；**共享草稿删除走 `self.store.delete` 绕过 pending**（state.rs:2515），apply 失败 abort 时草稿已物理丢失 | state.rs:2462-2521 |
| F6 | `cascade_to_branch` 只推进 active 版本，**不刷新灰度快照** | state.rs:2542-2598 |
| F7 | `apply_branch_delete`/`apply_project_delete` 仅扫描 `branch_prefix`/`project_prefix`（`p/{pid}/...`）删除；**顶层新前缀（如 `tpl/`）不会被自动清理** | state.rs:1673, 1564 |
| F8 | `version_history` 扫描 `v/` 前缀仅跳过 `/snap`、`/diff` 后缀；`prune_versions` 只删 version/snap/diff 三键 | state.rs:625-655, 754-800 |
| F9 | `PublishBlocked` → **HTTP 422**（非 409）；`NoDraft` → 409；`LimitExceeded` → 429 | server/crates/dsh-api/src/lib.rs:255-270 |
| F10 | dsh-publish `publish()` 在 apply **之后**从**已清空**的 value_draft 重算 warnings → Warn 模式当前返回垃圾告警（所有 required 报 "required but unset"） | server/crates/dsh-publish/src/lib.rs:198-230 |
| F11 | gRPC watch 与 SSE watch 重放均为"相邻版本快照 diff"（`snapshot_of` + `compute_diff`）；发布事件 changes 在 apply 内由物化前后快照 diff 产生 | server/crates/dsh-api/src/grpc.rs:270-300、lib.rs watch_branch |
| F12 | secret 恒密文入快照；`apply_secret_policy` 在输出端统一掩码/解密（reveal 需数据面 token 或管理会话+审计 `config_reveal`）；gRPC `value_to_proto` 对 Secret 置 `***`+masked=true | lib.rs apply_secret_policy、grpc.rs:79-96 |
| F13 | 结构发布对每分支 bump 版本、值不变、灰度序号同步 bump、清理失效草稿/绑定 | state.rs:1714-1855 |
| F14 | UI 草稿保存为"结构全量逐行收集"（PUT draft 全量值集），发布仅含已保存草稿 | admin/app.js:1306（saveDraft） |
| F15 | dev token 日志行 `开发数据面 token = ...`（dsh-cli/src/main.rs:854）；灰度身份头 X-Dsh-Instance/X-Dsh-Labels；CI e2e job 串行跑 scripts/*.sh | dsh-cli、.github/workflows/ci.yml |
| F16 | openapi 仅覆盖管理面 45 路径（数据面走 gRPC）；check-contracts.sh 只校验 proto 编译/openapi 结构/schema 必需 $defs 与 audit 枚举存在性；storage schema 中 BranchState 落后于代码（缺 draft_rev/gray_seq） | api/openapi.v1.yaml、scripts/check-contracts.sh、schema/storage.v1.schema.json |
| F17 | 仓库内无任何既有插值/模板代码，五方案均为从零新增 | grep 全 crates |

---

## 1. 统一评分表（1-10，总分 60）

| 维度 | P1 发布物化 | P2 读取解析 | P3 混合派 | P4 共享最小侵入 | P5 强校验派 |
|---|---|---|---|---|---|
| ① 需求契合度（"发布后输出处自动最新值"、字符串字段范围、共享字段引用） | 8 | **9** | 8 | **9** | 8 |
| ② 架构正确性与代码库契合度（Raft 确定性/快照 diff/共享级联/灰度/回滚/watch/多出口/secret） | **9** | 6 | 6 | 7 | 8 |
| ③ 边界健壮性（环/悬空/歧义/转义/类型转换/性能/兼容迁移） | 8 | 8 | 8 | 8 | **9** |
| ④ UI/API/契约完整性 | 8 | 8 | 7 | **9** | 7 |
| ⑤ e2e 预案完整性与可执行性 | 8 | 8 | 8 | 8 | **9** |
| ⑥ 实现复杂度与风险（越低越高分） | **8** | 5 | 7 | 6 | 7 |
| **总分** | **49** | 44 | 44 | 47 | 48 |

> 排名：**P1（49）＞ P5（48）＞ P4（47）＞ P2 = P3（44）**。架构正确性/风险两维权重最高，故 P1 胜出；P5 为最接近的备选。

---

## 2. 各方案简评

### P1 发布时物化派（胜出）
- 亮点：单一物化点（materialize_resolved）使 HTTP/gRPC/SSE/watch/渲染/SDK **全部零改动天然一致**（F11：发布事件与 watch 重放的 diff 自动携带装配结果）；raw 模板层放在 `p/{p}/b/{b}/raw/{v}`，与 keys.rs 子树布局一致，**分支/项目删除自动回收**（F7）；**唯一**明确处理"共享 Auto 级联 × 活跃灰度快照"一致性（F6 是真实缺口）；secret 全禁引用，与"apply 无密钥"约束严格吻合；错误分类、限额、确定性排序完整；7-9 人日为五者最低风险。
- 硬伤：多处把 publish_blocked 写成 409（实为 422，F9）；词法严格——`{"a":1}`、`${var}` 等 JSON/模板文本在 Block 下无法发布（自身风险表已承认）；e2e 多个场景假设"部分草稿发布保留其他字段"（违反 F3/F14，脚本会挂）；未写结构发布时 gray-raw 的同步前移（F13）。

### P2 读取/输出时解析派
- 亮点："最新值"语义最强（共享 `{shared:KEY}` 读时 live，Manual 模式也即时生效）；tolerant 词法（`{` 后非名字起始按字面量，JSON 友好）；结构级 opt-in 开关隔离旧项目；读取兜底永不 500 + strict 可选；SecretResolver/AccessMode 接口划分清晰；断言覆盖矩阵表是五者中最好的测试组织方式。
- 硬伤：需改动**每一个输出入口**（snapshot/render/admin/gRPC/watch/SSE/UI/SDK）并引入读放大、缓存失效、secret_derived masked 语义（proto masked 字段被赋予新含义，SDK 兼容风险）；共享 live 破坏"历史版本可复现"（自认取舍）；结构字段进命令 wire 需全集群升级纪律；14-20 人日且回归面最大；watch changes 的解析时机（稳定事件扇出解析 vs gray 事件原文）是长期契约漂移源。

### P3 混合派
- 亮点：**激活式扫描**（字符串中无合法引用 token → 整串字面量）是五者中最优雅的兼容词法，零开关解决旧数据误伤；快照存模板 + get_config/get_config_resolved 两个读出口统一解析，改动集中；事件 changes 在 apply 内对解析后快照 diff（确定性成立）；场景 C 把"watch 事件含联动字段"作为显式断言，是唯一把 watch 一致性写进 e2e 主链路的方案；版本级缓存设计（restore 清空）正确。
- 硬伤：get_config 语义变更波及所有调用方（管理面版本历史/diff/promote 展示全部变为解析值，未逐一讨论）；gRPC GetItem 为取单值仍解析整快照（性能未讨论）；解析发生在 sm 读锁内（P2 明确锁外解析，P3 未提）；共享只能经绑定引用，直接引用共享项不支持。

### P4 共享字段与最小侵入派
- 亮点：绑定 + `{shared:key}` 直接引用**双模型**最贴合需求"引用共享字段"（无需先建结构项）；共享页 refs 增加 kind(binding|template) + 删除守卫扩展；detail.errors 字符串兼容 + 新增 detail.diagnostics 结构化并行的兼容策略最佳；UI 引用助手/防抖预览/错误高亮是五者中最完整的 UX；同分支多依赖级联去重（修复 F5 版本风暴）；共享 Auto"先只读预演、零写入再 save_pending"与 F4 abort 语义吻合；B5 场景正确理解了草稿隔离语义。
- 硬伤：tpl/、tpl-gray/ 为**顶层前缀**，分支/项目删除不回收（F7，方案未处理，会成为存储泄漏与脏数据）；活跃灰度在 Auto 级联后快照陈旧未处理（F6）；tolerant 词法下拼写错误静默字面量（仅靠 UI 缓解）；共享值字面量（不解析共享模板）弱于 P1 的消费分支上下文解析。

### P5 强校验/依赖图/可测试性派
- 亮点：**硬错误分类表**（语法/secret/环不受 PublishPolicy::Warn 降级）是策略模型上最严谨的设计；`ResolveAtomic::SecretRef`/RedactedView 从**类型上**杜绝解析器接触密文（解析签名无 Cipher）；`dependencies_dirty` 复用 bindings_dirty 模式解决 Manual 模式空草稿发布守卫（F5/F13 契合）；共享级联按分支聚合单版本（修复 F5 风暴）；错误码 × (草稿/发布/级联/Warn) 行为矩阵和边界对账表 + DoD + 密文特征串（edek/ct）泄漏扫描，e2e 完备度最高。
- 硬伤：tpl/{project}/{branch}/{version} 同为顶层前缀泄漏（F7）；灰度 × 级联间隙未提（F6）；`{key}` 仅当前组可解析（过于保守，跨组必须显式，需求示例形态受影响）；结构发布的清理/硬拦规则表述前后反复；词法严格摩擦同 P1。

---

## 3. 胜出方案：**P1（发布时物化派）**

决定性优势（对照代码）：
1. **零读路径改动 = 零行为漂移**。快照存装配结果，发布事件 changes、watch/SSE/gRPC 重放 diff（F11）天然携带最终值；P2/P3 必须改造全部输出入口并在 watch 契约上打补丁，回归面和长期维护成本根本不同。
2. **存储布局与代码库契合**。raw 层位于分支子树内（F2/F7）：分支删除、项目删除、dump/restore 自动覆盖；P4/P5 的顶层 `tpl/` 会泄漏孤儿键。
3. **唯一覆盖"共享级联 × 灰度"真实缺口**（F6 已证实 cascade_to_branch 不动灰度）；P2 靠 live 读顺带解决，P3/P4/P5 均未处理。
4. **安全模型最简**：secret 全禁引用 + apply 不接触密钥（F12），掩码体系零新增语义；P2 的 secret 派生字符串把 reveal 面扩大到任意 string 字段。
5. **Raft 确定性论证与现有架构（F3/F4）严丝合缝**：Block 失败依赖 apply abort 原子性即可成立（仅需修 F5 的 store.delete wart）。

### 值得吸收的其他方案优点（4 项，落地到 P1 修订）
1. **【自 P5】硬错误分层**：语法错误、secret 引用、环/自引用为不可降级硬错误（即使 PublishPolicy::Warn 也拒绝），并采用 P5 §4.3 的"错误码 × 阶段 × Warn 行为"矩阵；同时吸收其 `dependencies_dirty`（BranchState serde default 新字段）支撑共享 Manual 模式的空草稿发布守卫与"下次发布重算"语义。
2. **【自 P5/P4】共享级联按分支聚合去重**：一次 SharedPublish 对同一 (project,branch) 只推进一个版本（修复 F5 现状逐 usage 多版本风暴），事件仍每分支一条。
3. **【自 P3】激活式扫描词法**：字符串内不存在任何合法引用 token → 整串按字面量（不要求转义、不报错）；存在 ≥1 个合法 token → 该串进入严格解析。消除 `{"a":1}`/`${var}` 类合法字符串被 Block 的最大 UX 缺陷，同时保留拼写错误的显式报错。
4. **【自 P4】错误结构兼容 + UI 引用助手**：发布 409/422 detail 保留既有 `errors: string[]`，新增可选 `diagnostics: [{code,group,key,offset,chain,token}]`；草稿页增加引用助手（列出可引用字段与共享项、secret 置灰）与"预览装配"。若一期不做 `{shared:key}` 直接引用，至少落地 refs kind 展示与助手 UI；（可选二期）吸收 P4 的直接共享引用 + 删除守卫 kind 扩展。

---

## 4. P1 自身遗漏/事实错误与开发前必修清单

对照真实代码核实，按"阻塞开发 / 定版决策 / 验收落实"分级：

### A. 事实错误（阻塞，不改会直接做错）
1. **HTTP 状态码**：`Error::publish_blocked` 映射 **422**（lib.rs:262，F9），非 P1 通篇的 409；`NoDraft` 才是 409。e2e 断言、openapi 描述、文档全部按 422 修正。
2. **共享发布原子性的前置缺陷**：`apply_shared_publish` 用 `self.store.delete(shared_draft_key(...))` 物理删除共享草稿（state.rs:2515，F5），绕过 pending_ops；一旦按 P1 §4.3-F 引入"级联 Block → 整体失败"，apply abort 会丢弃共享项写入但**草稿已被硬删**。必须先把该删除改为 `delete_pending`，否则 Block 策略下共享草稿数据丢失。
3. **warnings 透传**：dsh-publish 在 apply 后从已清空的 value_draft 重算 warnings（F10），当前 Warn 模式返回垃圾告警。P1 §4.5 已指出"需改为随 apply 结果透传"，落实为必须项：`ApplyOutcome`/内部返回值携带 warnings，publish/gray/structure/shared 四条路径一致。
4. **部分草稿发布语义**：草稿是完整值源（F3/F14），PUT draft 为增量合并。P1 e2e §9-D2/7/8 等场景"只提交单字段后发布并断言其他字段仍解析"**会失败**（其余字段从快照消失）。脚本必须先 GET 活动值+草稿合并为全量草稿再 PUT（对齐 UI saveDraft 全量模式）；同时在文档中明确"目标字段变更需经一次全量草稿发布（UI 默认即如此）"。
5. **结构发布 × 灰度**：apply_publish_structure 会把 gray-snap 键序号前移（F13）；P1 只写了"结构发布复制 raw 层"，未写 **gray-raw 同步前移/复制**。补上，否则结构发布后级联重算灰度时 raw 层错位。

### B. 设计定版决策（开发前必须拍板）
6. **词法兼容规则**：采用吸收项 3 的激活式扫描替换 P1 §2.2 的全局严格词法；并明确 `{{}}` 单独出现、`{{literal}}` 无合法引用时的字面量行为（对齐 P3 的兼容表并写入单测）。
7. **裸名歧义策略**：P1"跨组必须唯一，否则 ambiguous（无同组遮蔽）"与 P3/P2"同组优先"二选一定死。建议：**同组命中优先，跨组多候选报 ambiguous**（易用与明确折中），错误提示给出候选 `group/key` 列表。
8. **共享 string 项自身是否可含模板**：P1 允许（按消费分支命名空间解析），P3/P4/P5 一律字面量。保留 P1 语义可加分但显著增加级联复杂度（共享发布需对每个消费分支独立解析）。建议一期保留，但列为独立测试面；若工期紧可降级为字面量（与 P4 一致）并写明差异。
9. **raw 层命名与契约**：`p/{p}/b/{b}/raw/{v}` 与 `gray-raw/{seq}` 落进 keys.rs 常量；确认不干扰 version_history（F8，raw/ 在 v/ 之外，安全）；prune_versions 增删 raw 键；rewrap（KEK 轮换，F 表 state.rs:380-436）确认 raw 层不含密文、无需处理——写成验收断言。
10. **storage schema**：新增 TemplateLayer $def；注意现有 schema 已落后代码（BranchState 缺 draft_rev/gray_seq，F16），本次只做增量、不顺手重构，check-contracts 保持通过。

### C. 验收落实项
11. preview 端点（POST .../preview）：linearized_read 门控、secret 恒 `***`（复用 apply_secret_policy，不提供 reveal）、PA 越权 403、无会话 401、不写 draft_rev/版本；openapi 增量 + check-contracts 通过。
12. e2e 脚本按已验证的仓库惯例落地：dev token 日志行（F15）、SSE 有界重试模式（dev-single-demo.sh:74-89）、灰度身份头、四格式渲染断言、密文/明文双泄漏扫描（吸收 P5 的 edek/ct 特征串检查）、字节级双状态机确定性断言、raw 键裁剪泄漏检查；脚本断言状态码用 422。
13. CI：interpolation-demo.sh 并入 ci.yml e2e job（与 dev-single/gray/cluster-demo 并列）；core 单测覆盖激活式词法全表、环/深度/限额、secret 拒绝、Warn 保留原文、确定性；UI 最小手工清单或 CDP 脚本。

---

## 5. 评审结论：**PASS WITH CONDITIONS**

方案方向正确（发布时物化 + 稀疏 raw 层），与代码库架构契合度最高、风险最低，可进入开发；但必须在开工前完成上表 A 类 5 项修订（状态码 422、共享草稿删除走 pending、warnings 随 apply 透传、e2e 全量草稿合并、结构发布 gray-raw 前移）与 B 类 4 项定版（激活式词法、裸名歧义策略、共享模板语义、raw 键契约），并按下述门禁验收：

**验收门禁（全部满足方可合入）**
1. `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --workspace` 全绿（interpolate 单测含词法兼容全表）。
2. `./scripts/check-contracts.sh` 通过（openapi preview 路径 + schema TemplateLayer）。
3. 新增 `scripts/interpolation-demo.sh` 退出码 0：覆盖基础装配/转义/Block 错误矩阵（422）/歧义/环/悬空/secret 拒绝（含明文+密文特征串全量 grep）/共享 Auto 级联（含灰度刷新与分支去重单版本）/Manual/回滚/灰度转正下量/结构演进/全输出入口一致性（snapshot、四格式、SSE watch changes、gRPC masked、SDK）。
4. 确定性：同一命令序列在两个独立状态机实例 dump 字节相等；三节点集群（复用 cluster-demo 模式）输出逐字节一致。
5. 无泄漏红线：测试 secret 明文与密文字段串（edek/ct）不出现在任何响应/日志/审计/dump 中（reveal 受控路径除外并单独校验）。
6. raw 层生命周期：publish/gray/rollback/promote/abort/结构发布/裁剪/分支删除/项目删除/备份恢复各路径键数断言（无孤儿键）。

（说明：本报告为评审交付物，按任务要求写入 dev_docs/field-interpolation/oracle-evaluation.md；除此之外未改动任何源码。）
