# 方案 5：强校验 / 依赖图 / 可测试性派 —— 物化输出 + 模板账本 + 发布门禁

> 镜头：优先保证**环可检测、secret 不可泄漏、所有输出入口可被同一套 e2e 断言锁定**。
> 核心取舍：**发布时确定性物化**（读路径零解析、所有输出天然一致），但保留**稀疏模板账本**（sidecar）
> 以支持共享级联、Manual 更新后重解析、回滚后再次发布；解析内核是纯函数库，状态机 apply 只做确定性计算。

---

## 0. 结论摘要（给评审的 10 行）

1. 只有 **非 secret 的 String 项** 参与插值（本地项目 item 与已发布 String 共享项可作**引用源**）；secret 永远不可被引用。
2. 语法：同组 `{key}`、跨组 `{group/key}`、共享 `{@shared_key}`；`/` 禁止出现在键名中（现有 `valid_key_name` 已保证），天然无歧义；`{{` / `}}` 转义。
3. 解析时机：**结构发布做静态图校验；发布/灰度/级联时物化**；snapshot 存最终值（与现有存储形状完全相同）；读取（HTTP snapshot、/config、gRPC、SSE、SDK、CLI）**永不解析**。
4. “最新值” = **最新发布/最新级联后的版本值**：普通发布固化；共享 Auto 级联原子重算依赖字段并推进版本；Manual 置 `dependencies_dirty`，下次发布重算；历史版本/rollback 不可变。
5. 依赖图：每分支维护“字段 → 引用目标”有向边（BTree 确定性排序），Kahn/Tarjan 检环；**环、secret 引用、语法错误是不可降级的硬错误**，即使 `PublishPolicy::Warn` 也拒绝。
6. Secret 传播：解析器输入是 **RedactedView**（Secret → 不可读哨兵），任何引用 Secret 的边在静态与运行期双重拒绝；错误/告警/审计/日志只含字段名与错误码，不含值。
7. 模板账本：`tpl/{project}/{branch}/{version}` 稀疏保存含 `{}` 的原始模板（仅内部），随版本裁剪/回滚/灰度转正一起搬运；用于级联重算与审计。
8. 接口影响：proto / `snapshot` 响应形状 **不变**；storage schema 仅增 `BranchState.dependencies_dirty`（serde default 兼容）；openapi 增预览/诊断端点与错误码说明。
9. 完整 e2e：新增 `scripts/interpolation-e2e.sh`（HTTP 全入口 + secret 泄漏扫描 + 环/边界/共享/灰度/回滚 + 输出一致性）、扩展 `scripts/sdk-grpc-contract-test.sh`、新增 `scripts/ui-e2e-interpolation.js`，全部进 CI e2e 门禁。
10. 主要风险：模板账本与版本裁剪一致性、共享级联“每分支只推进一个版本”的语义变化、旧数据含字面花括号需转义、Warn 模式下错误字段的占位策略。

---

## 1. 语法与作用域

### 1.1 参与字段

| 位置 | 是否解析模板 | 能否作为引用源 | 说明 |
|---|---|---|---|
| 分支 item，`type=string` 且 `secret=false` | ✅ | ✅ | 唯一的“模板字段”与“可被引用字段” |
| 分支 item，`secret`（`type=secret`） | ❌（密文，不解析） | ❌ 禁止引用 | 违规为硬错误 `ERR_REF_SECRET` |
| 分支 item，Int/Float/Bool/Json/Array | ❌（非字符串，不解析） | ✅（按 §3 转换） | 需求只要求字符串字段可写引用 |
| 已发布共享项，`type=string` 且 `secret=false` | ❌（共享库值视为叶子，不解析花括号） | ✅ 通过 `{@key}` | 避免全局共享图跨项目级联/成环 |
| 已发布共享项，其他类型 | ❌ | ✅（非 secret，按 §3 转换） | |
| 已发布共享项，`secret=true` | ❌ | ❌ 禁止引用 | 硬错误 |
| 共享引用项（`ItemDef.shared=true`） | 按其绑定共享项类型决定：string 非 secret 可作模板/引用源，secret 不可 | 同左 | 绑定后类型须一致（现有约束） |

### 1.2 引用命名空间（显式、无歧义）

现有键名/组名字符集为 `[A-Za-z0-9._-]` 且禁止 `/`，因此：

| 写法 | 目标 | 解析规则 |
|---|---|---|
| `{key}` | **当前组**内 item `key` | 只在声明字段所在 group 查找；找不到 → `ERR_REF_UNKNOWN`，不回退到其他组/共享 |
| `{group/key}` | 跨组 item | 按**首个且唯一** `/` 切分为 group、key；两者须存在；多于一个 `/` 为语法错误 |
| `{@shared_key}` | 已发布共享项 | `@` 后为完整共享 key（可含点号，不再按 `/` 切分；含 `/` 非法） |
| 其他（含 `::`、`project/branch/key` 等） | 不支持 | 语法错误；**明确不支持跨项目引用**（需求只要求项目内 + 共享） |

- 大小写敏感：`{Port}` 与 `Port` 精确匹配，不存在的名字报未知引用，不自动小写化。
- 不做空白裁剪：`{ host }` 为非法引用名（错误提示给出合法字符集），避免隐形歧义。
- 同名消歧：组内同名跨组用 `{group/key}`；本地与共享同名必须用 `{key}` / `{@key}` 区分，**没有隐式回退**。
- 引用项的绑定共享项（`shared=true`）作为模板源或引用源时，与普通 item 走同一张图。

### 1.3 花括号、转义与边界语法

解析器从左到右扫描，规则固定：

| 输入片段 | 结果 | 说明 |
|---|---|---|
| `{{` | 字面量 `{` | 转义 |
| `}}` | 字面量 `}` | 转义 |
| `{合法引用}` | 替换结果 | 见 §1.2 |
| `{{field}}` | 字面量 `{field}` | 两个 `{{` + `field` + `}}`，不解析 |
| `{{{field}}}` | `{` + 解析结果 + `}` | 例：field=X → `{X}` |
| 未闭合 `{...` | `ERR_REF_SYNTAX` | 硬错误 |
| 空引用 `{}` / `{@}` / `{g/}` / `{/k}` | `ERR_REF_SYNTAX` | 硬错误 |
| 嵌套 `{a{b}}` 或引用内出现 `{`、空白、非法字符 | `ERR_REF_SYNTAX` | 硬错误 |
| 单独的 `}`（非 `}}`） | 字面量 `}` | 兼容旧字面量，不强报错 |
| 字符串内无 `{` | 快速路径，原样返回 | 零额外存储（不进模板账本） |

限制：单模板引用数量 ≤ `MAX_INTERP_REFS = 1024`；模板长度上限沿用 `MAX_VALUE_BYTES = 64KiB`；
解析后单字段字符串长度 ≤ `MAX_VALUE_BYTES`（超限 `ERR_REF_TOO_LARGE`）；解析深度 ≤ `MAX_INTERP_DEPTH = 16`。

> 兼容性说明：旧版本已物化的 snapshot 字符串即使含 `{...}` 也**永远不会被重新解析**（读路径无解析），
> 因此旧版本/旧数据读取零变化；新版本发布时若草稿里存在未转义且无法解析的 `{...}`，发布门禁会明确报错
> 并提示用 `{{` / `}}` 转义，不会静默改义。

---

## 2. 解析时机与“最新值”语义

### 2.1 统一原则：发布/级联时物化，读路径零解析

- **结构发布（`PublishStructure`）**：校验语法、引用目标的静态存在性、secret 引用、结构级环（模板文本随结构？不，结构不含值；对已有分支账本 + 草稿预览做诊断；真正值级图在分支发布时全量建）。
  说明：模板值在分支层（draft/账本），结构发布只做**结构约束可判定的部分**：新增/删除/改名后清理失效账本字段；对现役分支账本做图校验，环/secret 引用若模型可达则硬拦截？——见 §4 门禁分层。
- **草稿保存（`DraftUpdate`）**：在 apply 内做“输入合法性预检”：语法、未知引用（按当前结构+已发布共享）、secret 引用、引用名类型存在性；失败整体拒绝（原子，不写草稿）。**值未填/目标暂缺可以保存**（编辑中态），发布时拦截。
- **发布（`Publish` / `GrayPublish` / `SharedPublish Auto cascade`）**：全量建图 → 检环 → 解析/物化 → 限额检查 → Block/Warn 判定；通过后写“已解析快照”（仍是 `SnapshotMap`，String 已是最终结果）+ 同事务写模板账本。
- **读取路径**：`snapshot_of`、`get_config`、`get_config_resolved`、HTTP `/snapshot`、管理面 `/config`、`/v1/.../config` 各格式渲染、gRPC `GetConfig/GetItem/watch`、SSE watch、SDK、CLI/导出 **全部直接读同一份已物化快照**，不再解析、不读当前草稿/共享库。
- **“最新值”**：指“最新一次成功发布/级联所依据的已发布值”。修改被引用字段后，**发布产生新版本时**所有依赖它的模板字段在同一次发布中一起完成物化并进入新版本；旧版本内容不可变。

### 2.2 各场景语义表

| 场景 | 行为 | 输出是否变化 | 版本/事件 |
|---|---|---|---|
| 草稿更新 / 草稿预览 | 草稿隔离；预览端点按“草稿覆盖 + 当前 active 账本”模拟解析，返回每字段结果/错误/依赖边；不落库、不影响输出 | 否 | 无 |
| 普通发布 `Publish` | 解析模板并物化；同一版本内所有依赖字段一起更新 | 是 | 新 active_version；`ValuePublish` 事件 diff 为物化后值 |
| 已发布历史版本查询 `?version=N` / 显式版本 gRPC | 直接读 `v/N` 的已物化快照 | 否（永远固定） | 无 |
| 回滚 `Rollback` | 复制目标版本已物化快照 + **模板账本**；不重新解析 | 回到旧值 | 新版本 `Rollback`；之后再次发布可用账本模板重算 |
| 灰度 `GrayPublish` | 与普通发布同一 `materialize_resolved`；灰度快照物化 + 灰度账本 `tpl-gray/{seq}` | 仅灰度客户端看到新值 | `gray=true` 事件，diff 为物化值 |
| 灰度转正 `GrayPromote` | 复制灰度已物化快照 + 灰度账本到新 active_version | 全量切新值 | `gray=true`，之后删灰度账本 |
| 灰度下量 `GrayAbort` | 删除灰度快照/账本，稳定版不变 | 否 | `gray=true` 回落事件 |
| 共享更新 Auto | 先预检所有绑定分支（含模板依赖）；按分支聚合，**每分支一个版本**：更新共享项值并重算所有受影响模板字段，其余字段原样保留 | 是（相关分支） | `SharedCascade`，diff 含共享项 + 依赖字段 |
| 共享更新 Manual | 只推进共享版本；标记受影响分支 `dependencies_dirty=true`；不立即改快照 | 否 | 无版本；分支下次发布重算 |
| 跨项目引用 | 不支持（语法层拒绝），无跨项目共享/级联副作用 | — | — |
| 所有输出入口 | 统一读已物化快照，因此 HTTP snapshot、/config 四格式、gRPC、SSE、SDK、CLI 天然字节级同源 | 一致 | — |

### 2.3 共享级联与 Manual 重解析（模板账本的必要性）

现有 `cascade_to_branch` 只替换共享项自身；若字符串字段模板引用了共享项，必须重算依赖链。
且快照只存最终值，无法从最终值反推原始模板，因此引入**内部 sidecar 模板账本**：

```
tpl/{project}/{branch}/{version}      -> { "version": N, "templates": { group: { key: authored_template } } }
tpl-gray/{project}/{branch}/{gray_seq} -> 同上（灰度发布写；转正移入 tpl/，下量删除）
```

- **稀疏存储**：只保存“ authored String 值含 `{` 或 `}`”的字段（纯字面量不需要模板）。
- **不进入任何 wire**：HTTP/gRPC/SSE/SDK 不暴露；storage schema 不描述内部 KV 键。
- **生命周期**：随版本裁剪 `prune_versions` 同步删除；随 `dump_all/restore` 自然复制（确定性）；随 rollback/gray promote 复制；随结构发布清理已删除/非 String/secret 字段的账本项。
- **Auto 级联**：读取该分支 active 版本的快照 + 账本，把新共享值注入解析上下文，只重算模板账本中的字段（按依赖图拓扑序），生成新版本；**同一分支多字段引用同一共享项只推进一个版本**（修复现有逐 usage 多次 cascade 的版本噪音，需按项目/分支 group 后统一提交）。若重算失败（长度/深度等）：
  - `Block`（默认）：整次 `SharedPublish` 拒绝，共享库也不推进（先全量 preflight 再写，原子）；
  - `Warn`：受失败影响的字段保留旧值并在事件/审计附 warning（不产生半截字符串），其余正常级联。
- **Manual**：`apply_shared_publish` 扫描 `shared_usage` 及“模板依赖指向该共享项”的分支，只置 `BranchState.dependencies_dirty=true`；`Publish` 守卫改为
  `value_draft.is_empty() && !bindings_dirty && !dependencies_dirty` 时拒绝；发布时从未改动的模板账本字段也按最新共享值重算。发布成功清零该标记。

### 2.4 草稿/预览语义

- 草稿保存只读写 draft，不触碰 active 快照。
- 新增管理面只读端点 `POST /api/v1/projects/{p}/branches/{b}/interpolation-preview`（或 `GET .../preview?draft_rev=`）：
  - 输入：可选草稿覆盖、目标版本（默认 active）；
  - 输出：每字段 `resolved`（secret 恒 `***`）、`errors[]`（code/path/message，无值）、`graph`（nodes/edges/cycle 路径）、`warnings[]`；
  - 不做持久化，不推进版本，不触发级联；供 Admin UI 与排障使用。
- Admin UI：模板字段输入框显示引用提示（`{key}` / `{group/key}` / `{@key}`）、可用引用下拉（只列非 secret 源）；草稿页展示只读“解析预览”；引用 secret 时前端即时提示但最终以服务端校验为准；发布前展示错误列表（可点击定位字段）。

---

## 3. 被引用值的类型转换与 Secret 安全

### 3.1 确定性转换表（引用源 → 字符串）

| 源类型 | 转换结果 | 备注 |
|---|---|---|
| String | 原样（若其自身也是模板字段则先递归解析） | 多跳解析，受深度限制 |
| Int | 十进制有符号整数（`i64::to_string`） | 例 `-42` |
| Float | 最短可往返十进制（与 serde_json 序列化一致）；禁用 NaN/Inf（非法值本就不应入库，遇则 `ERR_REF_TYPE`） | 例 `1.5`、`2.0` 输出 `2.0` 还是 `2` 由统一函数固定并单测锁定（建议 `serde_json::Number` 文本 `2.0`） |
| Bool | `true` / `false` | 小写 |
| Json | 解析后按**字典序键**压缩序列化为单个 JSON 文本（无多余空白） | 保证确定性；非法 JSON（理论上已被 validator 拦）→ `ERR_REF_TYPE` |
| Array | 元素按既有 `render_env` 语义以 `,` 连接（元素为字符串原样，不额外加引号） | 与 ENV 输出一致；空数组 → `""` |
| Secret | **禁止**：`ERR_REF_SECRET` | 任何包装/间接方式也不允许 |

- 解析器对所有类型使用同一 `canonical_string(&Value) -> Result<String, RefError>` 纯函数，单测覆盖每个类型与极值（`i64::MIN/MAX`、`1e308`、空数组、嵌套 JSON、Unicode 字符串）。
- 源字段未设置（缺值）→ `ERR_REF_UNSET`（发布时 Block 拦截；草稿保存允许）。

### 3.2 Secret 安全设计（硬规则 + 多层防御）

1. **静态层**：结构已知的 secret item、绑定到 secret 共享项的 shared item，被引用时在草稿保存/结构发布/分支发布全部拒绝 `ERR_REF_SECRET`。
2. **运行层（RedactedView）**：即使静态检查遗漏（如旧数据/手工状态），解析器只接收：
   ```rust
   enum ResolveAtomic { Plain(Value), SecretRef } // SecretRef 不携带密文也不携带明文
   ```
   解析器遇到 `SecretRef` 直接返回 `ERR_REF_SECRET`，不执行任何解密、不格式化密文。
3. **解析入口不持有 Cipher**：`dsh-core` 解析函数签名不含 `Cipher`/密钥，从类型上杜绝解密。
4. **错误/告警/审计/日志**：只包含 `path(项目/分支/组/字段)`、`code`、引用名字与长度类指标；
   `Debug/Display` 对 `ResolveError` 自定义实现，永不拼接值/密文。审计 `Action` 仅记录 `interpolation_validated` / `shared_published` 等，`detail` 只含 version/错误码计数。
5. **输出掩码策略不变**：secret 项在 snapshot/admin 默认/gRPC/SSE 仍 `***`；`reveal=true` 与数据面 token 的既有策略不变；解析只产出非 secret String，因此不会让明文 secret 以“字符串字段”形式绕过 `apply_secret_policy`。
6. **SSE / diff**：模板字段的 diff 是其最终非 secret 字符串（可能包含从非 secret 字段拼出的值，属预期）；secret 项自身 diff 仍经 `mask_event_for_wire` 变 `***`。测试必须扫描 SSE/diff/日志/审计响应中是否出现测试 secret 明文与密文特征串。
7. **间接泄漏禁止**：禁止“把 secret 写进 Json/Array/共享字符串再引用”的任何路径（这些类型本身也不是模板；若共享项 secret=true 同样禁止）。文档明确：若未来要支持 secret 派生输出，须另立带权限标记的类型，不在本方案范围。

---

## 4. 图算法、健壮性与校验门禁

### 4.1 依赖图定义

- 节点：`(group, key)` 字段 + 共享节点 `@shared_key`（仅作叶子，不自成模板边）。
- 边：模板字段 → 其模板中引用的每个目标（同组/跨组/共享）。同一引用出现多次只记一条边，保留首次出现顺序用于错误展示；图内部用 `BTreeMap` / `BTreeSet` 排序。
- 边类型：`Local`（同组）、`Cross`（跨组）、`Shared`；共享边不参与环（共享项不解析模板），但参与“共享变更影响集合”。
- 模板字段若引用另一个模板字段，形成多跳链；解析按拓扑序求值，**不依赖 map 迭代顺序**。

### 4.2 环检测

- 使用 DFS 三色 / Tarjan，按 `group`、`key` 字典序遍历，保证同一输入总是报告**确定的**环路径。
- 自引用 `a -> a`、两节点环 `a <-> b`、多跳环 `a -> b -> c -> a` 全部检出；错误信息返回闭合路径（如 `g/a -> g/b -> g/a`），只含字段名。
- 环是**硬错误**：`PublishPolicy::Warn` 也不能绕过；`Publish` / `GrayPublish` / `SharedPublish` Auto 预检 / 草稿保存（可判定时）均拦截。
- 多跳深度超限（链长 > 16）单独报 `ERR_REF_DEPTH`（即使无环）。

### 4.3 悬空引用与类型问题

| 错误码 | 触发 | 草稿保存 | 发布/灰度 | 级联 | Warn 行为 |
|---|---|---|---|---|---|
| `ERR_REF_SYNTAX` | 非法/未闭合/空引用/嵌套/空白/非法字符 | 拒绝 422 | 拦截 | — | **硬错误**仍拦截 |
| `ERR_REF_UNKNOWN` | 目标组/item 不存在；`@shared` 不存在 | 拒绝 422 | 拦截 | — | 可 Warn（字段保留原文模板） |
| `ERR_REF_SECRET` | 引用 secret 本地项/共享项 | 拒绝 422 | 拦截 | — | **硬错误**仍拦截 |
| `ERR_REF_UNSET` | 目标字段无值 | 允许保存 | 拦截 | 若共享刚发布缺失不会发生（已校验） | 可 Warn（保留原文模板） |
| `ERR_REF_CYCLE` | 环路径 | 若图可判定则拒绝 422 | 拦截 | 预检拦截 | **硬错误**仍拦截 |
| `ERR_REF_DEPTH` | 解析链深度 > 16 | 允许保存 | 拦截 | 预检拦截 | 可 Warn（保留原文模板） |
| `ERR_REF_TOO_LARGE` | 解析结果 > 64KiB / 引用数 > 1024 | 允许保存 | 拦截 | 预检拦截 | 可 Warn（保留原文模板） |
| `ERR_REF_TYPE` | 目标类型不可转换/内部非法 JSON/NaN | 拒绝 422（若已知类型） | 拦截 | 预检拦截 | 可 Warn（保留原文模板） |

> “Warn 保留原文模板”只适用于非 secret、语法合法的字段：输出中保留 authored 字符串（字面量 `{...}`），不会被误解析；
> 事件/告警中明确列出。硬错误集合（语法、secret、环、自引用）永远拒绝，确保安全与状态机不进入不可判定态。

### 4.4 校验放置（分层、防绕过）

1. **结构草稿保存 `StructureDraftSet`**：沿用现有结构校验；允许保存引用语法文本（结构不含值），不改。
2. **结构发布 `PublishStructure`**：
   - 校验结构约束（现有 `validate_structure`）；
   - 若结构中不存在 secret 源？无需；对分支模板账本中引用已删除/改名 item/类型变化为 secret 的字段：清理账本项并硬拦截/或要求分支处理（建议：结构发布 Block 时直接返回受影响字段清单，要求先改草稿/发布？为避免结构演进死锁，允许清理失效模板为原字符串并 warning 记录；secret 化变更则硬拒绝直到字段值不含引用）。方案采用：**结构发布清理已删字段账本；若 item 类型改为 secret 而账本/草稿含引用 → 硬错误**。环/secret 引用同样硬错误。
3. **草稿更新 `DraftUpdate`（apply 内，确定性）**：对本批 updates 中 String 值解析语法并做静态检查（未知目标、secret、自引用、已知类型转换）；失败整体拒绝，不修改 draft、不推进 `draft_rev`。
4. **预览端点**：与发布同算法的非落库预检，返回完整错误/图/解析结果，供 UI 提前暴露问题。
5. **发布 `Publish` / `GrayPublish` / `SharedPublish(Auto)`（apply 内）**：全量建图（draft 覆盖 + active 账本模板合并）→ 环/深度/大小/secret/未知/未设/类型全量收集（不短路，方便一次修完）→ Block 拒绝（无任何状态变更）或 Warn 按 §4.3 生成结果与 warnings → 写快照 + 账本。
6. **读取兜底**：读取不做解析；不存在的防御分支仅在调试诊断端点提示“该值含花括号但来自历史快照，按字面量返回”，避免历史数据误伤。
7. **确定性（Raft）**：所有解析在 `StateMachine::apply` 内完成，只读状态机内已持久化结构/草稿/账本/共享已发布项；禁止读墙钟/请求/环境变量/随机数。排序全用 BTree；共享解析通过 `get_shared` 状态读取（已发布版本，非草稿，避免 apply 依赖未发布草稿的不可复制态）。同一日志在任意节点重放得到相同快照字节。

### 4.5 限额与性能

- 新常量放 `dsh-core/src/limits.rs`：`MAX_INTERP_REFS=1024`、`MAX_INTERP_DEPTH=16`、`MAX_INTERP_BYTES=64*1024`（复用 `MAX_VALUE_BYTES` 也可，保留别名清晰）。
- 解析复杂度：建图 O(字段数 + 引用数)，解析 O(V+E+输出字节)；项目上限 10k item，发布路径开销在毫秒级；账本只存模板字段，存储增量小且随版本裁剪。
- 读路径零额外 CPU/存储；不增加缓存失效复杂度（无读时缓存）。
- 账本体积上限：单版本账本序列化不超过 `MAX_DIFF_BYTES`（超限发布报 `ERR_LIMIT_EXCEEDED`，与 diff 限额一致）。
- 确定性输出：所有遍历按 BTree；同一模板重复解析结果一致；float/json 转换函数固定版本（升级需单测锁定，避免跨版本差异影响重放——账本重放只在 apply 生成，不跨版本解释旧账本；旧账本重算仅在新发布时按当前代码，日志重放始终用同一二进制）。

---

## 5. 演进、兼容与接口影响

### 5.1 数据兼容

- `SnapshotMap` / `Value` 形状不变：解析结果就是 `Value::String`；所有旧客户端、proto、openapi、SDK 无需改协议。
- 旧版本快照（含字面 `{...}`）读取不变；旧分支无 `tpl/` 账本 → 视为“无模板字段”，行为退回当前逻辑。
- 新字段 `BranchState.dependencies_dirty: bool`（serde `#[serde(default)]`，false），旧快照/旧日志反序列化兼容；schema/storage.v1.schema.json 的 BranchState 增加可选字段并更新 required 列表策略（保持可选）。
- `VersionRecord` 不变（账本用独立 KV 键，不侵入快照/日志形状）；Raft 命令枚举不变（Publish/SharedPublish 等复用，解析策略由既有 `policy` 控制，不新增 wire 枚举；确定性字段不新增）。
- 旧草稿若含未转义 `{...}` 且并非合法引用：保存草稿/发布时新版会报 `ERR_REF_UNKNOWN` 或语法错误；这是有意的显式失败（不静默改变字面量），发布说明/升级指南要求检查并转义。对已有 active 版本无影响。
- 灰度/回滚/版本裁剪：补上账本键的复制/删除；`prune_versions` 同步清理；`restore_all` 不特殊处理（KV 全量恢复）；`admin snapshot` 自动包含。

### 5.2 契约变更评估

| 契约 | 是否变更 | 内容 |
|---|---|---|
| `proto/config.v1.proto` | **否** | 快照已物化，wire 形状不变；错误码只走 HTTP/状态码/Status message |
| `api/openapi.v1.yaml` | 是（增量） | 新增 `POST /api/v1/projects/{p}/branches/{b}/interpolation-preview`（管理会话）；补充错误码/字段说明（`ERR_REF_*`）；响应模型不破坏既有 |
| `schema/storage.v1.schema.json` | 是（增量可选字段） | BranchState 增 `dependencies_dirty`（bool，可选/default false）；其余实体不变 |
| SDK（TS/Go/Python） | 无需改协议；建议补一个“已物化值”断言用例 | 读到的 string 即最终值；测试脚本扩展 |
| Admin UI | 需小改 | 模板提示/引用下拉/错误列表/解析预览（`app.js`、`index.html`、`styles.css`） |

### 5.3 文件级改动清单（实施阶段参考，非本轮修改）

| 文件 | 改动 |
|---|---|
| `server/crates/dsh-core/src/interpolate.rs`（新增） | 纯解析器：`parse_template`、`canonical_string`、`build_graph`、`detect_cycles`、`resolve`、`RedactedView`、错误类型与详单测 |
| `server/crates/dsh-core/src/lib.rs` | `pub mod interpolate;` 导出 |
| `server/crates/dsh-core/src/limits.rs` | 新常量 `MAX_INTERP_*` |
| `server/crates/dsh-core/src/validator.rs` | 复用语法/静态引用校验（或在 interpolate 层调用）；不改现有 `validate_value` 语义 |
| `server/crates/dsh-core/src/model.rs` | `BranchState.dependencies_dirty`（default）；模板账本结构体（可选，仅内部序列化） |
| `server/crates/dsh-core/src/state.rs` | `apply_draft_update` 预检；`materialize_resolved` 接入图解析/账本读写/Warn 策略；`apply_publish` / `apply_gray_publish` / `apply_rollback` / `apply_gray_promote` / `apply_gray_abort` 搬运/清理账本；`apply_publish_structure` 清理/硬拦；`apply_shared_publish` + `cascade_to_branch` 按分支聚合、预检、重算、原子失败；`prune_versions` 清账本；新增 `template_key`/`gray_template_key` 键 |
| `server/crates/dsh-core/src/command.rs` | 无需新命令（复用现有 + 幂等 request_id）；如需要记录 preview 不落命令 |
| `server/crates/dsh-core/src/keys.rs` | 新 key helper（如未集中定义则按现有模式加） |
| `server/crates/dsh-publish/src/lib.rs` | 发布结果 warnings 正确透传（现有 Warn 用草稿重算的缺陷修正为复用 apply 产出/预检）；错误映射保留 `ERR_REF_*` detail；级联模式行为同状态机 |
| `server/crates/dsh-render/src/lib.rs` | 原则上不动（输入已是解析后的 Value） |
| `server/crates/dsh-api/src/lib.rs` | 新增 interpolation-preview handler + 路由；branch_detail 可带 `templates`/诊断（可选，注意 secret 掩码）；错误码序列化；审计 detail 不含值 |
| `server/crates/dsh-api/src/grpc.rs` | 不改（GetConfig/GetItem/Watch 读快照） |
| `server/crates/dsh-api/admin/app.js`/`index.html`/`styles.css` | 模板输入提示、非 secret 引用下拉、预览/错误展示 |
| `schema/storage.v1.schema.json` / `api/openapi.v1.yaml` | 上述增量字段/端点；`scripts/check-contracts.sh` 保持校验通过并补丁断言 |
| `scripts/interpolation-e2e.sh`（新增）、`scripts/interpolation-boundary-test.sh`（可合并）、`scripts/ui-e2e-interpolation.js`（新增）、`scripts/sdk-grpc-contract-test.sh`（扩展）、`.github/workflows/ci.yml`（e2e job 增步骤） | 完整门禁（见 §6） |
| `docs/03-structure.md` / `docs/08-curl.md` / `README.md` | 语法、转义、secret 限制、错误码、示例 |

### 5.4 工作量预估（粗估）

| 模块 | 人日 |
|---|---|
| interpolate.rs + 单测（语法/类型/环/限额/secret） | 2.0 |
| state.rs 接入（draft/publish/gray/rollback/cascade/结构清理/裁剪/账本） | 3.5 |
| publish/api/preview/UI 小改/契约 | 2.0 |
| e2e 脚本 + SDK/gRPC/UI 扩展 + CI | 2.0 |
| 文档与回归修复 | 1.0 |
| **合计** | **约 10.5 人日**（不含评审与跨方案整合） |

---

## 6. 完整 e2e 测试预案

### 6.1 测试分层总览

| 层 | 位置/命令 | 覆盖重点 |
|---|---|---|
| L1 core 单测 | `cargo test -p dsh-core interpolate`（`interpolate.rs` 内 `#[cfg(test)]`） | 语法表、转义、类型转换、环/深度/大小、secret 拒绝、确定性、图算法 |
| L2 状态机单测 | `cargo test -p dsh-core state`（在 state.rs 或 tests） | 发布物化、草稿隔离、Warn/Block、账本、rollback/gray、共享 Auto/Manual 级联、裁剪、旧数据兼容 |
| L3 发布编排单测 | `cargo test -p dsh-publish` | warnings 透传、secret 加密与解析互斥、幂等 |
| L4 API 集成/HTTP e2e | `bash scripts/interpolation-e2e.sh` | 真实 dev-single 进程：所有 HTTP 入口一致性、边界、泄漏扫描、错误码 |
| L5 gRPC/SDK 契约 | 扩展 `scripts/sdk-grpc-contract-test.sh` + 三语言 SDK 断言 | GetConfig/GetItem/Watch 读到同一物化值、secret masked、灰度 resolve |
| L6 UI e2e | `node scripts/ui-e2e-interpolation.js` | 草稿引用输入、预览显示、secret 引用报错提示、发布后展示 |
| L7 集群/确定性 | 扩展现有 `scripts/cluster-demo.sh` 或新增场景 | 3 节点发布同字节快照、重启重放一致、共享级联同步 |
| L8 CI 门禁 | `.github/workflows/ci.yml` | fmt/clippy/workspace test/contracts/sdk/e2e 全绿；新增 e2e 脚本必须进 e2e job 并 `set -euo pipefail` |

### 6.2 单测用例清单（L1/L2 具体断言）

1. **语法表**（逐条断言 `parse_template` 输出）：
   - `"http://{host}:{port}/{path}"` → 3 refs + 字面量；`"{group/key}"` cross；`"{@shared.key}"` shared（含点号 key 完整）。
   - `"{{literal}}"` → 纯字面量 `{literal}`，0 refs；`"{{{host}}}"` → `{值}`；单独 `"}"` 字面量。
   - 非法：`"{"`、`"{}``、`"{@}"`、`"{g/}"`、`"{/k}"`、`"{g/k/x}"`、`"{a{b}}"`、`"{ host }"`、`"{a b}"`、`"{a::b}"`、`"{中文}"` 均 `ERR_REF_SYNTAX`。
   - 大小写：`{Port}` 不等同 `port`（未知引用）。
2. **类型转换**：String/Int(-42, i64::MIN/MAX)/Float(1.5)/Bool(true,false)/Json(键排序压缩)/Array(`["a","b"]` → `a,b`；空 → 空串)；`Value::Secret` 输入（构造 RedactedView/静态）→ `ERR_REF_SECRET` 且错误 Debug/Display 不含密文串。
3. **图/环**：自环 `a->a`；两节点 `a<->b`；三节点 `a->b->c->a`；无环 DAG 拓扑序稳定（打乱输入 Map 顺序断言输出错误路径/结果一致）；深度 17 链 `ERR_REF_DEPTH`；>1024 refs `ERR_REF_TOO_LARGE`；解析结果 >64KiB `ERR_REF_TOO_LARGE`；重复引用只计一条边。
4. **多跳解析**：`a="x"`、`b="{a}-y"`、`c="{b}-z"` → `x-y-z`；修改 a 后重新物化 b/c 同步；未设置源 `ERR_REF_UNSET`。
5. **secret 硬规则**：引用结构 secret item、引用 `secret=true` 共享项、shared 绑定 secret 项，在草稿保存/发布/预览/Warn 下均拒绝；错误 JSON 全文不包含测试 secret 明文 `S3CR3T-DO-NOT-LEAK` 及密文字段名 `edek`/`ct`。
6. **状态机语义（用 InMemoryStore 或测试状态机）**：
   - 草稿隔离：保存模板草稿不改变 `get_config`；发布后快照为物化值、账本已写。
   - Block 失败零副作用：环/超长/secret 引用发布失败后 `active_version`、`value_draft`、`draft_rev`、共享库、账本均不变（逐项断言）。
   - Warn：非硬错误字段保留原文模板 + warnings 非空；硬错误（环/secret/语法）仍失败。
   - Rollback：v1 物化旧值 + 账本；v2 新值；rollback 回 v1 得旧物化值与旧账本；再改源发布得新解析。
   - Gray：gray-publish 写灰度物化 + 灰度账本；stable 不变；promote 搬运账本并清灰度键；abort 删除灰度键。
   - Shared Auto：一个共享项被同分支两个模板字段引用 → 级联后该分支**只新增一个版本**且两字段均更新；SSE/事件 diff 含两者；预检失败（新值导致超长）时共享库与所有分支均未变（Block 原子）；Warn 下失败字段保留旧值并带 warning。
   - Shared Manual：共享发布不改分支快照、`dependencies_dirty=true`；无草稿也可通过守卫发布（或仅凭 dirty 标记）并清零；发布后模板字段用新共享值重算。
   - 结构演进：删除被引用 item → 账本清理 + 发布行为符合设计；item 类型改为 secret 且仍被引用 → 硬拒绝。
   - 裁剪：`prune_versions` 删除版本时对应 `tpl/` 键一起删除，无孤儿键；旧快照（无账本、含字面花括号）读取原样。
7. **确定性**：同一命令序列在两个独立 StateMachine 实例上 apply，snapshot 序列化字节相等；解析不读取 wall clock（把 now_ms 改不同值不影响快照内容，仅 ts 字段不同）。

### 6.3 新增 shell e2e：`scripts/interpolation-e2e.sh`

- 约定：`set -euo pipefail`；独立端口 `PORT=8392`、日志 `/tmp/dsh-interp-e2e.log`；`BIN` 可被 CI 注入；启动带主密钥（secret 场景必须）的 `--dev-single --admin-password admin123 --master-key-file /tmp/dsh-interp.key --http-addr 127.0.0.1:$PORT`；读取 admin token 与 log 中 dev token；定义 `assert_eq` / `assert_contains` / `assert_not_contains` / `expect_http_code` 辅助函数（用 python3 解析 JSON，不依赖 jq）。
- 关键请求/断言脚本骨架（实施时按此落地）：

```bash
#!/usr/bin/env bash
set -euo pipefail
BIN=${BIN:-server/target/debug/defing}
PORT=${PORT:-8392}
BASE=http://127.0.0.1:$PORT
LOG=/tmp/dsh-interp-e2e.log
KEY=/tmp/dsh-interp.key
KEY="$KEY" python3 -c 'import os;open(os.environ["KEY"],"wb").write(os.urandom(32))'
$BIN --dev-single --admin-password admin123 --master-key-file "$KEY"   --http-addr 127.0.0.1:$PORT >"$LOG" 2>&1 &
PID=$!; trap 'kill $PID 2>/dev/null || true' EXIT
for i in $(seq 1 40); do curl -sf $BASE/healthz >/dev/null && break; sleep 0.25; done
TOKEN=$(curl -sf -X POST $BASE/api/v1/login -H 'Content-Type: application/json' \
  -d '{"password":"admin123"}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
AUTH="Authorization: Bearer $TOKEN"; CT='Content-Type: application/json'
DEV_TOKEN=$(sed -n 's/.*开发数据面 token = \([a-f0-9]*\).*/\1/p' "$LOG")
DP="Authorization: Bearer $DEV_TOKEN"

# ---- 0. 准备共享项（非 secret） ----
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/shared -d \
 '{"key":"SHARED_HOST","type":"string","value":{"type":"string","str_value":"shared.example.com"}}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/shared -d \
 '{"key":"SHARED_PORT","type":"int","value":{"type":"int","int_value":9000}}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/shared -d \
 '{"key":"SHARED_SECRET","type":"secret","secret":true,"value":{"type":"string","str_value":"S3CR3T-SHARED-NO-LEAK"}}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/shared/publish -d '{"comment":"init","request_id":"sh-1"}' >/dev/null

# ---- 1. 建项目/结构 ----
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/projects -d '{"name":"interp-demo"}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X PUT $BASE/api/v1/projects/interp-demo/structure-draft -d '{
 "base_version":1,"groups":[
  {"name":"common","items":[
    {"key":"host","type":"string","required":true},
    {"key":"port","type":"int"},
    {"key":"enabled","type":"bool"},
    {"key":"ratio","type":"float"},
    {"key":"tags","type":"array"},
    {"key":"cfg","type":"json"},
    {"key":"token","type":"secret","secret":true},
    {"key":"shared_host","type":"string","shared":true}
  ]},
  {"name":"app","items":[
    {"key":"path","type":"string"},
    {"key":"base_url","type":"string"},
    {"key":"admin_url","type":"string"},
    {"key":"from_shared","type":"string"},
    {"key":"literal","type":"string"}
  ]}
 ]}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/projects/interp-demo/structure-draft/publish \
  -d '{"comment":"s","request_id":"s-1"}' >/dev/null
# 绑定共享引用项
curl -sf -H "$AUTH" -H "$CT" -X PUT $BASE/api/v1/projects/interp-demo/branches/dev/draft -d '{
 "updates":[
  {"group":"common","key":"host","value":{"type":"string","str_value":"api.example.com"}},
  {"group":"common","key":"port","value":{"type":"int","int_value":8080}},
  {"group":"common","key":"enabled","value":{"type":"bool","bool_value":true}},
  {"group":"common","key":"ratio","value":{"type":"float","float_value":1.5}},
  {"group":"common","key":"tags","value":{"type":"array","list_value":["a","b"]}},
  {"group":"common","key":"cfg","value":{"type":"json","json_value":"{\"b\":2,\"a\":1}"}},
  {"group":"common","key":"token","value":{"type":"string","str_value":"S3CR3T-LOCAL-NO-LEAK"}},
  {"group":"app","key":"path","value":{"type":"string","str_value":"v1"}},
  {"group":"app","key":"base_url","value":{"type":"string","str_value":"http://{common/host}:{common/port}/{path}"}},
  {"group":"app","key":"admin_url","value":{"type":"string","str_value":"{base_url}/admin"}},
  {"group":"app","key":"from_shared","value":{"type":"string","str_value":"https://{@SHARED_HOST}:{@SHARED_PORT}"}},
  {"group":"app","key":"literal","value":{"type":"string","str_value":"{{not_a_ref}}/{common/enabled}/{common/tags}"}}
 ],
 "shared_bindings":[{"group":"common","key":"shared_host","shared_key":"SHARED_HOST"}]
}' >/dev/null
curl -sf -H "$AUTH" -H "$CT" -X POST $BASE/api/v1/projects/interp-demo/branches/dev/publish \
  -d '{"comment":"v1","request_id":"p-1"}' >/dev/null

# ---- 2. 核心解析断言（管理面默认掩码） ----
CFG=$(curl -sf -H "$AUTH" $BASE/api/v1/projects/interp-demo/branches/dev/config)
echo "$CFG" | python3 -c 'import json,sys; g=json.load(sys.stdin)["groups"];
assert g["app"]["base_url"]=="http://api.example.com:8080/v1", g["app"]["base_url"]
assert g["app"]["admin_url"]=="http://api.example.com:8080/v1/admin"
assert g["app"]["from_shared"]=="https://shared.example.com:9000"
assert g["app"]["literal"]=="{not_a_ref}/true/a,b", g["app"]["literal"]
assert g["common"]["token"]=="***"'
# 数据面 token 默认解密：secret 真值可读但不得被引用
curl -sf -H "$DP" $BASE/v1/projects/interp-demo/branches/dev/snapshot | python3 -c '
import json,sys; g=json.load(sys.stdin)["groups"]
assert g["app"]["base_url"]=="http://api.example.com:8080/v1"
assert g["common"]["token"]=="S3CR3T-LOCAL-NO-LEAK"'
# 四格式渲染均含物化值（且 JSON/YAML/TOML 可解析）
for f in json yaml toml env; do
  BODY=$(curl -sf -H "$AUTH" "$BASE/v1/projects/interp-demo/branches/dev/config?format=$f")
  echo "$BODY" | grep -q 'http://api.example.com:8080/v1' || { echo "format $f missing resolved"; exit 1; }
done
```

> 实施时脚本继续包含以下**编号场景**（均逐条断言并打印 `PASS`）：

**场景 A：所有输出入口一致性**
- 从 `/api/v1/.../config`、`/v1/.../snapshot`（admin 与 dev token）、`/v1/.../config?format=json|yaml|toml|env`、`interpolation-preview` 提取 `base_url`/`admin_url`/`from_shared`，断言完全相等。
- SSE watch：先订阅 `/v1/.../watch`（dev token），再改 `common/host` 发布；断言事件 `changes` 中 `app/base_url`、`app/admin_url` 的新值为新 host 物化结果，`value_publish` 事件 `version` 递增；带 `after_version` 重放得到相同 diff（用 python 逐条比对）。
- gRPC：由 `sdk-grpc-contract-test.sh` 扩展场景断言 GetConfig/GetItem 返回 `http://...` 物化值与 `masked=true` 的 secret（`***`）；Watch 事件 diff 同样。
- SDK：TS/Go/Python 各至少读一次 snapshot 断言物化字符串（同一 fixture）。

**场景 B：最新值 / 历史不可变 / 回滚**
1. 记录 v2 的 `base_url`（host=api.example.com）。
2. 改草稿 `common/host=api2.example.com`（只提交该字段更新），发布 → v3；断言 v3 `base_url`、`admin_url` 自动变为 `api2.example.com`（依赖字段无需重新提交模板）。
3. 查询 `?version=2`（admin config 与 render）：仍为 `api.example.com` 旧值（历史不可变）。
4. `rollback` 到 v2 → 新版本 v4 内容为旧物化值；再用模板账本修改 `common/host=api3.example.com` 发布 → v5 `base_url` 正确解析（证明账本随回滚保留）。
5. 幂等：同 request_id 重发不增版本、解析结果不变。

**场景 C：secret 不可引用 + 泄漏扫描（硬门禁）**
- 草稿保存含 `{"group":"app","key":"leak","value":{"type":"string","str_value":"x={common/token}"}}`（先扩展结构或复用已有 string 字段）→ HTTP 4xx（validation），响应含 `ERR_REF_SECRET` 或等价消息；草稿`draft_rev` 未变。
- 引用共享 secret `{@SHARED_SECRET}` → 草稿或发布被拒（按 §4.4 分层，至少发布前 4xx），错误体不含 `S3CR3T-` 与密文特征。
- 对比：合法字符串字段拼非 secret 值可发布；SSE/diff 中 secret 项仍 `***`。
- **全量泄漏扫描**（脚本末尾）：`grep -R "S3CR3T-LOCAL-NO-LEAK\|S3CR3T-SHARED-NO-LEAK" /tmp/dsh-interp-*.out "$LOG" /tmp/audit*.json` 必须无命中（仅允许出现在“显式 reveal/数据面 token 读取响应”的受控临时文件，脚本对这些文件单独校验后删除，不扫描它们）；审计接口 `/api/v1/audit` 返回全文不得含 secret 明文与 `edek`/`ct` 字段；服务端日志不得含引用值。

**场景 D：环 / 边界语法拒绝（Block 与 Warn 均失败）**
- 结构增两个 string 字段 `cyc_a`/`cyc_b`（或临时新项目避免污染）：草稿 `cyc_a="{cyc_b}"`、`cyc_b="{cyc_a}"` → 保存若允许则发布 4xx，`detail` 含环路径 `cyc_a` 与 `cyc_b`；`active_version` 不变。
- 自引用 `self="{self}"` 同样拒绝。
- 对同一场景以 `--publish-policy warn` 重启（或第二端口实例）发布 → 仍拒绝（硬错误不可降级）。
- 语法边界：`{unclosed`、`{}`、`{@}`、`{g/}`、`{a{b}}` 保存草稿即 4xx `ERR_REF_SYNTAX`；`{{ok}}` 发布成功且输出 `{ok}`；未知引用 `{missing}` 草稿可存、发布 Block 拦截（Warn 时保留原文并给 warning）。
- 限额：构造 17 跳链（或单测覆盖 + 脚本用多字段链）发布被拒 `ERR_REF_DEPTH`/长度超限；大于 64KiB 结果被拒 `ERR_REF_TOO_LARGE`；拒绝后状态无变化。

**场景 E：共享 Auto 级联**
- 修改 `SHARED_HOST` 草稿并发布 `shared/publish`（默认 Auto）→ 断言：
  - `interp-demo/dev` 版本 +1（仅 +1，即使两个字段依赖共享项），快照 `app/from_shared` 更新为新 host/port；
  - SSE 收到 `shared_cascade` 事件且 changes 含共享项字段 + 依赖字段；
  - 旧版本查询保持旧值；
  - 共享发布响应/审计无 secret 明文。
- 原子失败：令共享项新值超长（或通过某分支共享项导致解析结果超限的夹具）发布 → 4xx，共享版本未推进、所有分支快照与版本不变（Block）。
- 对 secret 共享项发布更新：绑定它的分支若将其用于模板字段，模板字段引用被拒；secret 掩码输出不变，无泄漏。

**场景 F：共享 Manual 与 dependencies_dirty**
- 第二实例 `--shared-cascade manual`（独立端口/数据目录）：发布 `SHARED_HOST` 新值 → 不产生分支版本，snapshot 仍旧值；
- 请求分支 status/detail 断言存在待解析变更标记（API 可暴露 `dependencies_dirty`）；
- 不带草稿直接 `publish` 成功（守卫放行）→ 版本 +1，`from_shared` 更新为新值；若当前已有草稿则合并解析。
- 验证与 Auto 的版本数量/事件类型差异。

**场景 G：灰度与回滚交互**
- `gray-publish` 带新 host 模板草稿，规则匹配测试身份 → 灰度快照中 `base_url/admin_url` 新值，稳定 snapshot 旧值；`gray-status` 可见；
- `gray-promote` → 全量新值，后续普通发布仍能依据转正账本模板重算；`gray-abort` 分支再次 gray 后下量 → 稳定版旧值不变，灰度键清理。

**场景 H：结构演进**
- 删除 `common/host`（先改掉模板引用或直接发布结构）→ 结构发布按设计清理/硬拦，并返回明确错误；修改类型 string→secret 且仍有引用 → 硬拒绝；恢复后均正常。

**场景 I：旧数据/旧快照兼容**
- 通过 `admin snapshot`/KV 或在 core 单测注入：snapshot 中字符串为字面 `{host}` 且无 `tpl/` 键 → HTTP 读取原样返回 `{host}`（不被解析）；后续若无新发布该版本永远不变。
- 升级后首次发布含字面花括号且未转义 → 4xx 明确提示转义，而不是静默输出。

**场景 J：性能/规模冒烟**
- 创建 1000 个字符串字段（含 200 个模板、链深 ≤ 5），发布计时与快照大小在脚本预算内（例如 < 5s）；读路径耗时与未启用插值的基线无明显差（可选，非阻断；避免 flaky，仅在本地/bench 跑）。

**脚本收尾**：打印 `ALL INTERPOLATION E2E OK`；失败立即非零退出；`trap` 清理进程与临时文件；所有响应保存到 `/tmp/dsh-interp-e2e/*.json` 便于 CI 失败时上传。

### 6.4 gRPC / SDK / 集群 / UI 扩展细节

- **`scripts/sdk-grpc-contract-test.sh`**：在现有场景后追加（或新建 fixture 项目）：结构含 `base_url` 模板，发布后调用 gRPC `GetConfig` 断言 `app.base_url == "http://..."`、secret `masked=true` 且值 `***`；`GetItem` 取 `base_url` 一致；`Watch` 发布新 host 后事件 diff 中 `base_url` 为新物化值；gRPC 响应中不得出现 secret 明文。
- **SDK 契约（`scripts/sdk-contract-test.sh`）**：TS/Go/Python 各加一条断言：snapshot 返回的模板字段应为解析后的 URL 字符串（非 `{...}`），secret 仍 `***`；watch 事件解析值一致。
- **集群确定性（扩展 `scripts/cluster-demo.sh` 或新增 `scripts/interpolation-cluster-test.sh`）**：3 节点 dev 集群上创建项目+模板并发布；分别向三节点读同一版本，JSON 逐字节相等（用 python 规范化比较 groups）；对 leader 做一次重启/重放（沿用现有 cluster-demo 重启模式），快照与账本一致；共享 Auto 级联后三节点同一版本内容一致（验证 apply 确定性、无请求态/墙钟依赖）。
- **UI e2e（`scripts/ui-e2e-interpolation.js`，沿用现有 CDP 无依赖模式）**：
  - 打开草稿页，填入 `base_url = "http://{common/host}:{common/port}"`，断言输入框保留模板原文、预览区域显示解析后的 URL（不包含 `{`），并可看到可用引用提示；
  - 填入引用 secret 的模板，断言页面显示服务端返回的 `ERR_REF_SECRET` 错误且不显示 secret 明文；
  - 发布后刷新页面/切换分支，断言展示已解析值；切换历史版本展示旧解析值；secret 依然置灰/masked。
- **CI（`.github/workflows/ci.yml`）**：
  - `lint`/`unit` 自动覆盖新代码与 workspace 单测（确保 `interpolate` 测试在 `cargo test --workspace` 中）；
  - `contract` 需通过更新后的 openapi/schema 校验（`scripts/check-contracts.sh` 可加断言 preview path 存在、BranchState 含 `dependencies_dirty`）；
  - `e2e` job 新增步骤：
    ```yaml
    - name: interpolation e2e
      env: { BIN: ${{ github.workspace }}/server/target/debug/defing }
      run: ./scripts/interpolation-e2e.sh
    ```
    并在 sdk job 运行扩展后的 gRPC/SDK 契约；UI 脚本按现有 UI e2e 是否入 CI 的惯例纳入（若无头 Chrome 可用则在 e2e job 增加 `node scripts/ui-e2e-interpolation.js` 或单独 job）。
  - **门禁判定必须是脚本退出码**（`set -euo pipefail` + 每个断言失败 `exit 1`），不能只靠日志 grep；失败时把 `/tmp/dsh-interp-e2e` 与日志 `upload-artifact`。

### 6.5 边界用例对账表（确保无遗漏）

| 边界 | 期望 | 覆盖层 |
|---|---|---|
| `{{}}` / `{{field}}` / `{{{field}}}` | 字面量 / 字面量 / 花括号包解析结果 | L1 + L4 |
| 未闭合 `{`、`{}`、空 namespace `{@}`/`{g/}` | `ERR_REF_SYNTAX`，草稿即拒 | L1 + L4 |
| 引用内空白/非 ASCII/大写不匹配 | 语法错误或未知引用 | L1 + L4 |
| 同组/跨组/共享同名 | 显式语法分别命中；无隐式回退 | L1 + L4 |
| 自引用/2 节点环/3 节点环 | `ERR_REF_CYCLE` 硬拒绝（Warn 也拒） | L1 + L2 + L4 |
| 多跳链/深度 16 vs 17 | 16 通过、17 拒 | L1 + L2 |
| 悬空引用/未设值 | 草稿可存、发布 Block 拒；Warn 保留原文 | L2 + L4 |
| 引用 secret（本地/共享/绑定） | 全路径硬拒；无明文/密文泄漏 | L1 + L2 + L4 + L5 |
| int/float/bool/json/array 转换 | 确定字符串；极值/空/嵌套 JSON | L1 |
| 结果超 64KiB / 引用超 1024 | 发布拒绝无副作用 | L1 + L2 |
| 多入口输出（HTTP 各端点/格式/gRPC/SSE/SDK） | 同一物化值；secret 掩码策略不变 | L4 + L5 + L6 |
| 历史版本/回滚/灰度 promote/abort | 已物化值不可变；账本正确搬运/清理 | L2 + L4 |
| 共享 Auto 级联（单字段/多字段/失败原子/Warn） | 每分支单版本；全有或全无（Block） | L2 + L4 + L7 |
| 共享 Manual | 不立即变；dirty 标记；下次发布重算 | L2 + L4 |
| 旧快照含字面花括号 | 读取不解析、原样返回 | L2 + L4 |
| 结构删除/类型改 secret/重命名 | 清理账本或硬拒，不残留悬空引用 | L2 + L4 |
| 版本裁剪/备份恢复 | `tpl/` 键随裁剪删除、随 dump 恢复 | L2 + L7 |
| 确定性/多节点重放 | 同日志快照字节一致，不读墙钟/请求 | L2 + L7 |

---

## 7. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| 模板账本与版本/灰度/裁剪生命周期不同步 | 级联重算错误或键泄漏 | 账本键以版本号/灰度序号命名，集中 helper；单测逐路径断言（publish/gray/promote/abort/rollback/prune/dump） |
| 共享 Auto 级联改为“每分支单版本”影响现有版本号/事件预期 | 现有 e2e/客户端计数可能变化 | 在 g1/shared 相关测试与文档同步；事件字段 `changes` 保留全部变更；与现有 `SharedCascade` 兼容（不新增枚举） |
| 旧草稿含字面 `{}` 升级后发布被拒 | 升级摩擦 | 明确发布说明与错误提示（提示 `{{`/`}}`）；不改变已发布快照；可提供一次性诊断命令扫描草稿 |
| Warn 模式语义复杂（哪些错误硬拒/哪些保留原文） | 行为难预期 | §4.3 固定错误分类表并在单测/e2e 双覆盖；硬错误集合最小且安全相关 |
| 共享模板解析依赖已发布共享项 vs 草稿 | 非确定性/重放差异 | 解析只读状态机已发布的 `get_shared` 与已发布值；草稿不进 apply 解析上下文 |
| secret 通过错误消息/日志/diff 泄漏 | 严重安全事故 | RedactedView + 不持有 cipher + 错误自定义 Display + e2e 全量 grep 扫描 + 审计断言；secret 引用列为硬错误 |
| 性能：大量模板发布物化耗时/账本膨胀 | 发布延迟 | 只对模板字段建边/解析；BTree 线性算法；账本稀疏且限额；基准冒烟；读路径零开销 |
| 跨组/共享同名歧义 | 用户写错目标 | 显式语法 `{group/key}`/`{@key}`、无回退；预览返回解析来源；文档示例 |
| UI 预览生成 XSS/泄漏 | 前端风险 | 预览只走服务端且 secret 掩码；沿用现有转义/安全头；UI e2e 断言不显示 secret |

---

## 8. 验收标准（Definition of Done）

1. `cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --workspace` 全绿（含新增 interpolate/state/publish 单测）。
2. `./scripts/check-contracts.sh` 通过，openapi/schema 增量更新一致。
3. `./scripts/interpolation-e2e.sh` 退出码 0，覆盖场景 A–I 全部断言与 secret 泄漏扫描（强制）。
4. 扩展后的 `sdk-contract-test.sh`、`sdk-grpc-contract-test.sh` 通过（三语言 + gRPC）。
5. 集群/重放确定性用例通过（或扩展后的 cluster demo 通过）。
6. UI e2e（`ui-e2e-interpolation.js`）通过（若环境有无头 Chrome，按现有 UI e2e 方式纳入门禁）。
7. 文档更新：语法/转义/secret 限制/错误码/升级注意（旧草稿字面花括号）齐全。
