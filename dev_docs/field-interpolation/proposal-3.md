# 方案 3：混合派 —— 发布校验 + 统一解析核心层 + 输出端按需解析（依赖图与缓存）

> 子任务编号：proposal-3  
> 镜头：混合派。快照/版本保留**原始模板**（不物化解析结果），发布时做**语法与依赖图校验**，读取/输出时由**统一解析核心层**按需装配；以版本级**依赖图与有界缓存**控制正确性、性能与一致性。  
> 不改源码，本文件仅为设计方案。

---

## 0. 结论摘要

- **数据面存储不动**：版本快照仍保存原始字符串（包含 `{...}` 模板）。历史版本、rollback、灰度、diff/checkpoint、Raft 日志与存储 schema 全部兼容。
- **发布时强校验**：草稿保存只校验语法；`Publish` / `GrayPublish` / `PublishStructure` / 共享级联在 apply 内构建依赖图，检测悬挂、歧义、环、自引用、secret 引用、深度/大小限制。默认 `Block`（沿用 `PublishPolicy`），`Warn` 仅告警。
- **输出时按需解析**：`StateMachine` 的读取出口（`get_config` / `get_config_resolved`）统一调用 `dsh-core::interp` 解析器，HTTP `/snapshot`、管理面 `/config`、渲染 `/v1/.../config`、gRPC `GetConfig/GetItem`、Admin 预览、SDK 自动一致；watch 的 `changes` 用**解析后快照 diff** 计算，保证增量订阅者也能看到被引用字段的联动变化。
- **“最新值”语义**：以**已发布版本为单位**生效。修改目标字段并发布产生新版本，原模板在新版本快照中按新目标值解析；历史版本、rollback、灰度、共享 Auto 级联均按各自快照内容确定性解析。草稿不进入任何已发布输出。
- **缓存**：解析结果按 `(project, branch, kind, version, structure_version, resolver_version)` 做进程内有界 LRU 缓存，不持久化、不进 Raft、不影响状态机可复现；版本不可变使其天然安全。
- **契约零破坏**：`proto/config.v1.proto`、`api/openapi.v1.yaml`、`schema/storage.v1.schema.json` 无需结构性变更；旧数据中不含合法引用的字符串保持原样字面量。

---

## 1. 语法与作用域

### 1.1 谁参与作为模板源

| 类型/位置 | 是否解析模板 | 说明 |
|---|---|---|
| 项目字段 `ItemDef.ty == string` 且 `!ItemDef.shared` | **是** | 唯一模板源。字符串中包含合法引用语法时进入模板解析；纯字符串保持字面量。 |
| 项目字段 `shared == true` | 否 | 其值来自共享库并按分支 `shared_bindings` 物化到快照，共享值自身不支持模板，避免跨项目作用域与共享环。 |
| int/float/bool/json/array/secret 字段 | 否 | 即使文本内含花括号也不解析（如 JSON 值、数组元素、secret 密文）。 |
| 共享库 `SharedItem` | 否 | 共享库是跨项目扁平命名空间，不支持模板，避免共享项引用项目字段。 |

> 结论：只有“项目内非共享的 string 字段”能写模板；共享项通过结构标记 `shared=true` + 分支绑定成为项目字段后，**可被模板引用为目标**（见 1.3）。

### 1.2 兼容优先的模板激活规则（关键）

为了不破坏已有配置（例如字符串值 `{"interval":30}`、脚本片段、JSON 文本、URL 中的花括号），采用**激活式扫描**：

1. 先按“候选引用语法”扫描整个字符串：`{ident}` 或 `{group/ident}`，其中 `ident` 字符集为 `[A-Za-z0-9._-]+`（与 `valid_key_name` 一致），禁止空白、空内容、冒号等。
2. **若没有任何候选引用 token**：整串按普通字面量处理，不处理转义、不报错。旧数据 100% 不变。
3. **若至少有一个候选引用 token**：整串按模板文法**严格解析**：
   - `{{` → 字面量 `{`；`}}` → 字面量 `}`；
   - 其他不成对/非法花括号（空引用 `{}`、未闭合 `{`、含空白 `{ foo }`、非法字符）→ 语法错误 `TPL_SYNTAX`；
   - 引用 token 按出现顺序替换，字面量原样保留。

示例：

| 输入字符串 | 是否激活 | 结果/错误 |
|---|---|---|
| `http://{host}:{port}/x` | 是 | 解析为 refs `host`, `port` |
| `{"interval":30}` | 否（无合法 token） | 原样字面量，旧数据兼容 |
| `{{literal}} {port}` | 是（含 `{port}`） | `{literal} 8080` |
| `{{literal}}` | 否（无合法 ref） | 原样 `{{literal}}`（旧字面量） |
| `{port} {{}}` | 是 | `8080 {}` |
| `{port} {}` | 是 | `TPL_SYNTAX`（空引用） |
| `{port} {unclosed` | 是 | `TPL_SYNTAX`（未闭合） |
| `{ foo }` | 否（非合法 token） | 原样字面量；若同串另有合法 ref 则 `TPL_SYNTAX`（非法花括号） |
| `{Host}` | 是（若 Host 不存） | 大小写敏感 → `REF_NOT_FOUND` |

> 注：`{{}}` 单独出现不激活模板，作为旧字面量保留；与合法 ref 同串时才按转义语义输出 `{}`。此规则写入文档与单测，避免行为歧义。

### 1.3 引用命名空间与解析优先级

| 写法 | 含义 | 解析规则 |
|---|---|---|
| `{key}` | 同组优先的非限定引用 | 1) 当前组存在该 key → 命中；2) 当前组不存在 → 在快照全部组中查找；恰好 1 个命中 → 命中；多个 → `REF_AMBIGUOUS`（列出候选 `group/key`，按字典序）；0 个 → `REF_NOT_FOUND`。 |
| `{group/key}` | 限定项目字段 | 精确到组 + key；`/` 禁止出现在 key/group 中，分隔无歧义。组/项不存在 → `REF_NOT_FOUND`。 |
| `{shared:KEY}` | **不支持** | 冒号不在合法引用字符集；不会被识别为引用 token（按 1.2 规则可能成为旧字面量）。共享值必须经结构 `shared=true` 项 + 分支绑定后，以项目字段（`{shared_host}` 或 `{app/shared_host}`）引用。这样类型约束、分支绑定、Auto/Manual 级联语义完全复用现有模型，且无共享库与项目同名冲突。 |
| 跨项目引用 | **不支持** | 无项目命名空间；解析只读取当前版本快照。 |

- **同名冲突**：
  - 同组同名由结构校验禁止（`validate_structure` 已有 duplicate item key）。
  - 跨组同名：当前组局部遮蔽；其他组必须使用 `{group/key}`；在第三组使用 `{key}` 会歧义报错。
  - 共享库 key 与项目字段 key 处于不同命名空间；共享项只通过绑定落成项目字段，若绑定的项目字段 key 与共享 key 相同不产生冲突（模板解析看到的是项目字段）。
- **大小写**：严格区分大小写，不做规范化；`{HOST}` 与 `{host}` 是两个引用。
- **目标值类型**：任何已存在的项目字段（string/int/float/bool/json/array）都可被引用；**Secret 字段不可作为目标**（见第 3 节）。目标字段若未在快照中存在（可选字段未设置）→ `REF_NOT_FOUND`。
- **递归语义**：字符串目标若自身也是模板，先递归解析该目标，再嵌入；非字符串目标按第 3 节转为字符串后嵌入。

---

## 2. 解析时机与“最新值”语义

### 2.1 混合时机

| 阶段 | 行为 |
|---|---|
| 保存草稿 `DraftUpdate` | 对新增/修改的非共享 string 值执行**语法解析**（1.2 激活规则）；语法错误直接 `422 ERR_VALIDATION`，不落草稿。**不做引用存在性/图校验**（允许同一批更新中先写模板后写目标，也允许暂存待补目标）。共享绑定校验保持现状。 |
| 发布 `Publish` / `GrayPublish` | 先按现有 `materialize_resolved` 合成“草稿值 + 共享绑定物化值”得到**原始快照候选**；再在候选快照上构建依赖图并全量校验（环、自引用、悬挂、歧义、secret 目标、深度、大小、语法）；按 `PublishPolicy` Block/Warn 处理。校验通过后**原始模板原样写入版本快照**（`write_version_snapshot`），不写入解析结果。 |
| 发布结构 `PublishStructure` | 值不变（沿用旧快照原始值），但结构可能删除目标/把目标改为 secret/改类型。对每个分支当前快照用新结构对应的有效快照重新跑校验，按策略处理（默认 Block）。 |
| 共享发布 `SharedPublish` | Auto：现有 `cascade_to_branch` 把新共享值写入绑定项的新版本快照；级联前对新快照校验（模板图结构未变，但目标值可能变化触发大小/类型转换限制），失败按策略原子回滚整条命令。Manual：不产生版本、不改变输出（现有语义：引用分支下次发布物化新值）。 |
| 回滚 `Rollback` | 快照内容整体来自旧版本（原始模板 + 旧目标值），解析天然一致；不重新解析写入。 |
| 灰度 `GrayPublish` | 与普通发布同一校验/物化路径，存原始模板到 `gray-snap/{seq}`。 |
| 输出读取 | 在读取接口中按当前请求命中的版本快照解析（稳定版 / 灰度版 / 显式历史版本）。 |
| 草稿预览 | 建议新增管理面 `POST /api/v1/projects/{p}/branches/{b}/draft-preview`（或现有预览可选参数）：把“活动版本值 + 草稿增量 + 当前绑定”合并为临时快照，用同一核心解析器解析，**不落盘、不产生版本、不写 Raft**；secret 策略/审计沿用现有 `reveal` 通道（默认掩码）。UI 现有“查看配置”仍显示活动版本解析结果，草稿页可增加“预览装配”按钮调用该接口。 |

### 2.2 “最新值”的精确含义

- “发布后自动引用最新值”解释为：**在同一已发布版本快照内，目标字段取该版本的最新已发布值；发布目标字段的新版本后，活动版本输出自动得到新装配结果**。
- 草稿中的修改**不会**影响任何输出（草稿隔离，I4 不变）。
- 历史版本 `?version=N`：用版本 N 的原始快照解析，**输出永远稳定**，不受后续发布/共享更新影响。
- rollback 到 vN：生成新版本 vM，其快照内容 = vN 的原始模板 + 原始目标值；输出与 vN 相同。
- 灰度：命中灰度的客户端用 `gray-snap/{seq}` 解析；稳定客户端用 `active_version` 解析；互不影响。灰度转正把灰度原始快照写入新 active 版本，输出一致。
- 共享项更新：
  - Auto 级联：新共享值进入分支新版本快照的绑定字段；所有引用该字段（以及间接依赖它的字符串）在同一新版本中解析出新值。不依赖共享库当前值，历史版本仍可重放。
  - Manual：共享库发布不产生分支版本；分支输出继续解析其版本快照内的旧绑定值，直到下次 `Publish` 物化新共享值。这与现有 Manual 语义完全一致。
- 跨项目引用：不支持（避免“最新值”需要跨项目解析、缓存失效与权限传播）；共享库是唯一跨项目传播通道。

### 2.3 所有输出入口一致性

统一原则：**任何输出都从“解析后的 SnapshotMap”生成；原始快照只用于存储、编辑基线、diff/回滚原料与 watch 重放原料（重放前解析）**。

| 输出入口 | 实现位置 | 解析发生点 |
|---|---|---|
| 数据面 HTTP `GET /v1/projects/{p}/branches/{b}/snapshot` | `dsh-api/src/lib.rs::snapshot` | `StateMachine::get_config_resolved` 返回前解析（按灰度/稳定分流） |
| 管理面 `GET /api/v1/projects/{p}/branches/{b}/config` | `admin_config` | `StateMachine::get_config` 返回前解析 |
| 渲染端点 `GET /v1/projects/{p}/branches/{b}/config?format=yaml|json|toml|env&version=&reveal=` | `render_config` → `Renderer.render` | `get_config` 已解析；secret 掩码/解密在解析后执行 |
| gRPC `GetConfig` / `GetItem` | `dsh-api/src/grpc.rs` | `get_config_resolved` 已解析；`value_to_proto` 的 secret 掩码不变 |
| SSE `GET /v1/.../watch` | `watch_branch` / `watch_sse` | 实时事件由 apply 产生解析后 diff；`after_version` 重放对每个版本先解析再 diff |
| gRPC `Watch` | `grpc.rs::watch` | 同上（重放路径先解析相邻版本快照） |
| Admin UI 预览 | `admin/app.js::fetchCfg` → `/v1/.../config` | 自动得到解析结果；`reveal` 仍走原审计 |
| SDK（TS/Go/Python HTTP/SSE/gRPC） | 无改动 | 消费到的快照/增量已解析；无新增协议字段 |
| CLI/导出/脚本 | 走上述 HTTP/gRPC | 无独立解析路径；`/v1/.../config?format=env` 等自动一致 |

> Watch 一致性的特别处理：若只对原始快照做 diff，修改 `base_url` 时事件只含 `base_url`，订阅者缓存的 `endpoint` 不会更新。因此 `apply_publish` / `apply_gray_publish` / `apply_rollback` / `cascade_to_branch` 生成 `PublishEvent.changes` 时，对 `old` 和 `new` 各自解析后再 `compute_diff`；`watch` 历史重放同样对相邻版本解析后 diff。发布事件可能同时包含目标字段与所有受影响的引用字段（含多跳）。

---

## 3. 引用目标值类型转换与 secret 安全

### 3.1 转字符串规则（确定性）

| 目标 `Value` | 转字符串规则 | 备注 |
|---|---|---|
| `String(s)` | 若 `s` 是模板则递归解析后的字符串；否则原样 | 保留原始空白/Unicode/换行，不做 URL 编码 |
| `Int(i)` | 十进制 `i.to_string()` | 如 `6379` |
| `Float(f)` | 拒绝 NaN/Inf（发布校验拦截）；有限值用最短往返十进制规范化（`serde_json::Number::from_f64`/`ryu` 结果），`-0.0` 规范为 `0` | 全节点一致，避免平台浮点格式差异 |
| `Bool(b)` | `true` / `false`（小写） | 与现有 ENV 渲染一致 |
| `Json(s)` | 解析后重新紧凑序列化为字符串（无多余空白，键顺序按现有 `serde_json` 编译特性确定） | 避免原始文本空白差异影响缓存/事件 |
| `Array(items)` | 元素按原字符串以 `,` 连接（不 trimming、不转义） | 与现有 ENV 数组输出 `a,b` 对齐；文档注明含逗号元素有歧义但不改变数据本身 |
| `Secret(_)` | **禁止**：发布校验 `REF_SECRET_FORBIDDEN`；输出兜底不解析（保留原 token） | 永不调用解密，不产出密文/明文 |

- 引用的是 `shared=true` 项目字段时，其快照值已是绑定共享值（按该共享项类型），执行同一转换表；secret 共享项被绑为 secret 项目字段，同样禁止被引用。
- 目标值为空字符串合法，替换为空串。
- 一个字符串模板中同一引用出现多次：解析一次、复用结果；不改变字面量顺序。

### 3.2 Secret 安全策略（硬约束）

1. **不可被引用**：发布校验遇到任何指向 `Value::Secret`（项目字段或共享绑定项）的引用，默认 Block；`Warn` 模式记录告警但发布，**输出端兜底**遇到 secret 目标时保留原始字面 `{ref}`，绝不展开。
2. **解析器只处理 `Value` 枚举**：`Secret(Ciphertext)` 对解析器是不透明变体；任何分支都不可能调用 `Cipher::decrypt_secret`。解密只发生在解析完成后的 `apply_secret_policy`，且只作用于原本就是 `Value::Secret` 的项。
3. **杜绝间接泄漏**：禁止“string 字段引用 secret 后，`reveal=true` 解密再拼进字符串”的路径（因为目标校验阶段就拒绝，Warn 兜底也不解析明文）。因此：
   - `/snapshot`、gRPC、`/api/v1/.../config` 默认仍掩码 `***`；
   - `/v1/.../config?reveal=true` / 项目 token 只解密真正的 secret 字段，字符串引用字段不会出现 secret 明文；
   - watch 事件的 `changes` 中 secret 节点仍以原有 `Value::Secret`/proto masked 语义传递，不因解析产生明文；
   - 解析缓存只存 `Value`（secret 为密文），不存任何解密结果；
   - 错误信息/告警/审计只记录 `group/key`、引用文本、错误码，不记录值内容或密文。
4. **snapshot/日志/导出**：原始模板本身是普通字符串（用户输入的明文配置），属于既有存储语义；审计不新增敏感值字段。

---

## 4. 图算法与健壮性

### 4.1 依赖图模型

对单个候选/已发布快照构建：

- **节点**：`(group, key)`（按 `BTreeMap` 遍历，确定顺序）。
- **边**：对每个非共享 string 字段解析模板得到的每个引用，`source -> target`；未限定 ref 按 1.3 解析为实际 `(group,key)` 后加边。重复边去重但保留引用位置用于错误定位。
- **外部依赖**：无（共享值已物化进快照；不支持跨项目/直接共享命名空间）。
- 解析算法：
  1. 对全部 string 字段做语法解析（缓存 AST 可选）；
  2. 解析引用地址，收集问题 `REF_NOT_FOUND` / `REF_AMBIGUOUS` / `REF_SECRET_FORBIDDEN`；
  3. 对含边的图做三色 DFS（`White/Gray/Black`）+ 记忆化；遇到 Gray 节点即环，输出从环中最小 `(group,key)` 起始的确定路径（如 `app/a -> app/b -> app/a`）；自引用单独报 `REF_CYCLE`（路径 `a -> a`）；
  4. 记忆化结果按节点缓存；解析输出时同时累计字节数，超过限制立即报 `LIMIT_*` 并中止展开（防指数膨胀）；
  5. 同时可用 Kahn 拓扑排序给出确定性求值顺序（仅用于可选预热/诊断，结果与 DFS 记忆化一致）。
- **问题排序确定性**：按 `(group, key, ref_char_offset)` 排序后输出；同一快照在所有节点结果一致。

### 4.2 限制与边界（新增常量建议）

| 常量 | 建议值 | 触发结果 |
|---|---|---|
| `MAX_INTERP_DEPTH` | 32（最大引用链长度，单节点计深度 1） | 超过 → `LIMIT_DEPTH` |
| `MAX_REFS_PER_VALUE` | 256（单个字符串内引用 token 数） | 超过 → `LIMIT_REFS` |
| `MAX_TEMPLATE_BYTES` | 复用 `MAX_VALUE_BYTES` 64KiB | 已有校验 |
| `MAX_RESOLVED_VALUE_BYTES` | 256KiB（单个解析后字符串） | 超过 → `LIMIT_OUTPUT_SIZE` |
| `MAX_RESOLVED_SNAPSHOT_BYTES` | 32MiB（单快照解析后总字节） | 超过 → `LIMIT_SNAPSHOT_SIZE` |
| `RESOLVE_CACHE_ENTRIES` / `RESOLVE_CACHE_BYTES` | 512 条 / 32MiB（进程内，LRU） | 只影响缓存性能，不影响结果 |

- 数组/JSON 转字符串后的长度也计入输出大小。
- 空模板（纯空串）合法；全字面量不进入图。

### 4.3 校验放哪里、策略如何

| 位置 | 校验内容 | 失败行为 |
|---|---|---|
| 草稿保存 `DraftUpdate`（含 API 预校验与状态机 apply 双保险） | 模板语法（激活后的严格解析） | `422 ERR_VALIDATION`，带 `group/key` 与字符位置；不落草稿 |
| 发布 `Publish` / `GrayPublish`（apply 内） | 语法 + 全图引用存在性/歧义/环/自引用/secret 目标/深度/大小/输出大小 | 沿用 `PublishPolicy`：Block → `409 ERR_PUBLISH_BLOCKED`，detail 保留既有 `errors` 字符串并附结构化 `interp` 问题数组；Warn → 发布成功，告警写入 `PublishOutcome.warnings` 与审计 |
| 结构发布 `PublishStructure` | 新结构下现有快照的引用目标类型/secret 变化、悬挂 | 同 `PublishPolicy`；Block 时拒绝结构发布（不推进任何分支版本） |
| 共享发布 Auto 级联 | 受影响分支新快照的解析大小/类型转换限制 | 同 `PublishPolicy`；Block 时整条命令失败，不产生部分级联 |
| 读取/输出 | 防御性兜底：不 panic、不返回 500；遇到历史遗留非法/未解析项返回原字面 token + 诊断统计，并确保 secret 不展开 | 记录 metrics/log（仅坐标与错误码），Block 期正常数据不会触发 |

> 说明：现有 `materialize_resolved` 已返回 `(resolved, errs)` 并统一走 policy；方案把 `interp::validate_snapshot` 的 issues 合并到同一处判定，保持“完整性校验先收集后判定”的既有约定。

---

## 5. 演进、兼容、确定性、性能与存储

### 5.1 旧数据/旧版本兼容

- 旧快照、旧 diff、旧日志中的字符串值不含合法 `{ref}` token 时按字面量处理，输出与原行为逐字节一致。
- 旧日志重放：`Command` 枚举不新增/不修改变体，`apply` 对无模板数据结果不变；不会因新校验拒绝历史已发布数据（校验只作用于新命令与读取兜底）。
- 旧版本快照在升级后可被新解析器读取；模板若引用当时已存在的字段，得到与发布时相同的结果（因为版本快照内目标值固定）。
- **滚动升级注意**：未升级节点不懂解析，会输出原始模板字符串。因此集群升级纪律：**全集群节点升级完成后才启用模板**（可加发布时集群版本门禁作为可选增强）；单节点 dev-single 无此问题。

### 5.2 契约/存储/UI 影响

| 面 | 是否变更 | 说明 |
|---|---|---|
| `schema/storage.v1.schema.json` | 否 | 快照中的 Value 仍是 string；无新字段。仅可在描述中补充“string 可含模板”说明。 |
| `proto/config.v1.proto` | 否 | ConfigSnapshot/Value 形状不变；解析在服务端读取前完成。 |
| `api/openapi.v1.yaml` | 否（若不加草稿预览端点） | 既有端点响应形状不变；若采纳 P1 草稿预览端点则仅新增 path + 描述，不破坏既有。 |
| `scripts/check-contracts.sh` | 保持通过 | 不新增 audit action；发布告警复用 `publish` 审计 detail。 |
| Admin UI | 轻微 | 草稿编辑器增加提示（支持 `{field}`、`{{}}` 转义）；发布错误弹窗展示 `interp` 明细；预览弹窗自动显示解析结果；可选“预览装配”按钮。 |
| SDK | 否 | HTTP/gRPC/SSE 消费已解析结果；需在文档说明 watch `changes` 可能包含联动引用字段。 |

### 5.3 Raft apply 确定性与存储

- **纯函数**：解析器只依赖快照 `Value`（无墙钟、无网络、无共享库实时读取、无环境/locale 依赖）；浮点/JSON 转换固定规则。
- **发布校验/事件 diff 在 apply 内**：输入是命令 + 当前状态 + 注入时间；所有节点得到相同 issues、相同版本、相同事件；符合 D16。
- **缓存不进状态**：`ResolveCache` 是 `StateMachine` 的进程内瞬态字段（`Mutex<...>`），`Serialize`/`dump_all`/`restore_stream` 不包含它；`restore_stream`（快照安装/启动恢复）后清空缓存；`prune_versions`/项目删除时惰性失效。
- **存储**：快照保存模板原文而非展开值，体积基本不增（模板通常比展开值短）；无额外持久化依赖图（图中可由快照按需重建，缓存保存解析结果与可选 AST）。版本 diff/checkpoint 格式不变。
- **性能**：
  - 发布：O(V+E+输出字节) 构建图与校验，10k 项通常毫秒级；仅发布路径执行。
  - 读取：缓存命中 O(复制快照)；未命中 O(V+E+输出字节)；LRU 限制内存。解析缓存键含 `structure_version` 与 `RESOLVER_VERSION`，已发布版本不可变所以无脏读；Manual 共享更新不改版本 → 命中旧结果符合语义。
  - 可选二级优化：进程内对模板字符串 -> AST 做哈希缓存，避免重复解析；非必需。

---

## 6. 接口/数据形状（内部）

### 6.1 新模块 `dsh-core::interp`

```rust
// server/crates/dsh-core/src/interp/mod.rs
pub const RESOLVER_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    Ref(RefTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTarget {
    pub group: Option<String>, // Some = 限定 group/key; None = {key}
    pub key: String,
    pub raw: String,           // 原文，如 "{app/port}"
    pub offset: usize,         // 字符偏移，用于错误定位
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueCode {
    TplSyntax,
    RefNotFound,
    RefAmbiguous,
    RefSecretForbidden,
    RefCycle,
    LimitDepth,
    LimitRefs,
    LimitOutputSize,
    LimitSnapshotSize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InterpIssue {
    pub code: IssueCode,        // 序列化为 snake_case 字符串
    pub group: String,
    pub key: String,
    pub ref_text: Option<String>,
    pub path: Vec<String>,      // 如 ["app/a","app/b","app/a"]
    pub message: String,        // 不含任何配置值/secret 内容
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResolveResult {
    pub groups: crate::model::SnapshotMap,
    pub issues: Vec<InterpIssue>,
    /// 解析时被兜底保留原字面 token 的引用数（Warn/遗留数据观测）
    pub unresolved: usize,
}

/// None = 不激活模板（整串字面量）
pub fn parse_template(input: &str) -> Result<Option<Template>, InterpIssue>;
/// 语法检查（草稿路径）；仅语法，不查引用
pub fn validate_template_syntax(group: &str, key: &str, s: &str) -> Option<InterpIssue>;
/// 全图校验（发布路径）
pub fn validate_snapshot(groups: &SnapshotMap) -> Vec<InterpIssue>;
/// 按需解析（读取路径，纯函数）
pub fn resolve_snapshot(groups: &SnapshotMap) -> ResolveResult;
```

- `syntax.rs`：激活扫描、转义、token 化、错误定位。
- `graph.rs`：构建边、歧义解析、三色 DFS、环路径、拓扑序、限制检查。
- `resolve.rs`：值转字符串、记忆化解析、兜底原字面量、大小累计。
- `cache.rs`：`ResolveCache` / `CacheKey` / LRU 有界实现。

### 6.2 状态机读取 API 形状

保持既有方法签名与响应结构，新增内部辅助：

```rust
// 现有读取方法改为返回解析后的 groups（无模板时与旧行为一致）
pub fn get_config(&self, id, branch, version) -> Result<ConfigSnapshot, Error>; // 解析后
pub fn get_config_resolved(&self, id, branch, version, ctx) -> Result<ConfigSnapshot, Error>; // 解析后

// 新增内部/管理辅助
pub fn get_config_raw(&self, id, branch, version) -> Result<ConfigSnapshot, Error>; // 原始模板（编辑/导出核对用）
pub fn resolved_snapshot_of(&self, id, branch, version) -> Result<SnapshotMap, Error>; // 走缓存
pub fn resolved_snapshot_of_gray(&self, id, branch, seq) -> Result<SnapshotMap, Error>;
```

缓存键：

```rust
struct CacheKey {
    project: ProjectId,
    branch: BranchName,
    kind: CacheKind, // Stable(u64) | Gray(u64)
    structure_version: u64,
    resolver_version: u16,
}
```

### 6.3 忽略/兼容说明

- 原始快照中的模板值例如：
  ```json
  { "type": "string", "str_value": "{base_url}:{port}/{path}" }
  ```
- 输出 `/snapshot` / `config` 中为：
  ```json
  "endpoint": "http://10.0.0.1:8080/api/v1"
  ```
- 发布 Block 错误 detail 兼容既有 `errors` 字段并补充结构化问题：
  ```json
  {
    "errors": ["app/endpoint: reference cycle app/a -> app/b -> app/a"],
    "interp": [{
      "code": "ref_cycle", "group": "app", "key": "endpoint",
      "ref_text": "{b}", "path": ["app/a", "app/b", "app/a"],
      "message": "..."
    }]
  }
  ```

---

## 7. 文件级改动清单

| 文件 | 改动类型 | 内容 |
|---|---|---|
| `server/crates/dsh-core/src/interp/mod.rs` | 新增 | 模块入口、类型、公共函数、常量、单测组织 |
| `server/crates/dsh-core/src/interp/syntax.rs` | 新增 | 激活扫描/语法解析/转义/错误定位；参数化单测表 |
| `server/crates/dsh-core/src/interp/graph.rs` | 新增 | 引用解析（局部/限定/歧义）、建图、三色 DFS 环检测、限制、确定性排序 |
| `server/crates/dsh-core/src/interp/resolve.rs` | 新增 | 类型转字符串、记忆化解析、兜底策略、输出大小计数 |
| `server/crates/dsh-core/src/interp/cache.rs` | 新增 | 线程安全有界 LRU 缓存与键/失效 |
| `server/crates/dsh-core/src/lib.rs` | 修改 | `pub mod interp;` 导出 `ResolveResult`/`InterpIssue` |
| `server/crates/dsh-core/src/limits.rs` | 修改 | 新增 `MAX_INTERP_DEPTH`/`MAX_REFS_PER_VALUE`/`MAX_RESOLVED_VALUE_BYTES`/`MAX_RESOLVED_SNAPSHOT_BYTES`/`RESOLVE_CACHE_*` |
| `server/crates/dsh-core/src/validator.rs` | 修改 | 可复用 `validate_template_syntax`；发布校验保持既有 `validate_publish` 并在 materialize 合成后调用 interp |
| `server/crates/dsh-core/src/state.rs` | 修改 | ① `StateMachine` 增加瞬态 `resolve_cache: Mutex<ResolveCache>`（restore 清空）；② `apply_draft_update` 加 string 非共享模板语法校验；③ `materialize_resolved` 在共享物化后调用 `interp::validate_snapshot` 并纳入 policy/errs；④ `apply_publish_structure` 对新结构下的既有快照做 interp 校验；⑤ `cascade_to_branch`/共享发布级联名校验；⑥ 发布/灰度/回滚/级联事件的 `changes` 改为对解析后快照做 `compute_diff`；⑦ `get_config`/`get_config_resolved` 返回解析后 groups（缓存），新增 raw/解析辅助；⑧ 单测 |
| `server/crates/dsh-core/src/command.rs` | 不改 | 命令 wire 不变，旧日志兼容 |
| `server/crates/dsh-publish/src/lib.rs` | 修改（小） | Warn 模式 `warnings` 合并 `interp::validate_snapshot` 结果；发布结果/审计透传（不改变响应字段名） |
| `server/crates/dsh-api/src/lib.rs` | 修改 | 确认 `snapshot`/`admin_config`/`render_config` 走解析后接口；`watch_branch` 重放路径改用解析后相邻版本 diff；可选新增 `draft-preview` 端点（P1）；单测/集成断言 |
| `server/crates/dsh-api/src/grpc.rs` | 修改 | `watch` 重放路径改用解析后相邻版本 diff；GetConfig/GetItem 自动复用 `get_config_resolved`（无需改 value 映射） |
| `server/crates/dsh-render/src/lib.rs` | 不改 | 输入已是解析后 groups；现有 secret 掩码逻辑不变 |
| `server/crates/dsh-api/admin/app.js`（可选 `index.html`） | 修改（小） | 草稿输入提示/发布错误展示 `interp` 明细/预览装配按钮；不改变权限与鉴权路径 |
| `scripts/field-interpolation-e2e.sh` | 新增 | 完整 shell e2e（见第 8 节） |
| `scripts/field-interpolation-grpc.py`（可选内联） | 新增 | Python gRPC 数据面断言脚本（复用 sdk/python 生成桩） |
| `scripts/ui-e2e-interpolation.js`（可选） | 新增 | UI 预览/报错展示冒烟 |
| `.github/workflows/ci.yml` | 修改 | 增加 field interpolation e2e job/step 与单测断言命令 |
| `docs/03-structure.md` / `docs/04-draft.md` / `README.md` | 修改 | 语法、转义、命名空间、类型转换、secret 禁止、示例与 curl |
| `schema/storage.v1.schema.json` / `api/openapi.v1.yaml` | 仅描述（可选） | 若不加新端点则无结构性改动；描述中注明 string 可含模板 |

---

## 8. 完整 e2e 测试预案

### 8.1 测试分层与命令

| 层 | 内容 | 命令/脚本 |
|---|---|---|
| 1. 解析与图单测 | 语法表、转义、激活规则、命名空间、歧义、环/自引用、深度/大小、类型转换、secret、缓存淘汰与键 | `cargo test -p dsh-core interp` |
| 2. 状态机单测 | 原始快照保留、发布校验 Block/Warn、更新目标发布后输出、历史/rollback/gray、共享 Auto/Manual 级联、watch diff 含联动字段、结构发布校验、restore 清缓存 | `cargo test -p dsh-core state::tests`（或 `cargo test -p dsh-core`） |
| 3. API 集成/契约 | HTTP snapshot/admin/render 各格式、gRPC GetConfig/GetItem/Watch、SSE watch、audit 无泄漏 | `cargo test --workspace` + 新 e2e 脚本 |
| 4. Shell e2e | 真实 dev-single 进程，多场景全入口断言 | `bash scripts/field-interpolation-e2e.sh` |
| 5. SDK 契约 | 三语言 HTTP/SSE/gRPC 读到解析结果 | 现有 `scripts/sdk-contract-test.sh`、`scripts/sdk-grpc-contract-test.sh`（可扩展断言） |
| 6. UI 冒烟（可选） | Admin 草稿保存报错、预览解析结果、secret 仍掩码 | `node scripts/ui-e2e-interpolation.js` |
| 7. 集群/确定性 | 3 节点发布模板，leader/follower 输出一致；快照包含原始模板；重启/重放一致 | 扩展 `scripts/cluster-demo.sh` 或 `cargo test -p dsh-raft --test cluster` |
| 8. 门禁 | fmt / clippy / test / contracts / e2e | 见 8.7 |

### 8.2 新 e2e 脚本：`scripts/field-interpolation-e2e.sh`

脚本约定：复用 `dev-single-demo.sh` 模式（`BIN`、`PORT` 可覆盖；启动 `defing --dev-single --admin-password admin123 --allow-no-master-key`，登录拿 `AUTH`，打印 dev token 拿 `DP_AUTH`；用 `python3` 做 JSON 断言；`set -euo pipefail` + trap 清理）。为避免端口冲突使用独立端口（如 `8390` / gRPC `8391`）。

#### 场景 A：结构 + 基础装配（同组、跨组限定、转义、类型转换）

1. 建项目 `interp-demo`，结构草稿 v1：
   - `app`: `base_url` string required、`port` int、`path` string、`endpoint` string、`enabled` bool、`tags` array、`meta` json、`showcase` string；
   - `db`: `host` string、`url` string、`password` secret(secret=true)。
2. 发布结构 `s-1`。
3. 草稿（dev）：
   ```json
   {"updates":[
     {"group":"app","key":"base_url","value":{"type":"string","str_value":"http://10.0.0.1"}},
     {"group":"app","key":"port","value":{"type":"int","int_value":8080}},
     {"group":"app","key":"path","value":{"type":"string","str_value":"api/v1"}},
     {"group":"app","key":"endpoint","value":{"type":"string","str_value":"{base_url}:{port}/{path}"}},
     {"group":"app","key":"enabled","value":{"type":"bool","bool_value":true}},
     {"group":"app","key":"tags","value":{"type":"array","list_value":["x","y"]}},
     {"group":"app","key":"meta","value":{"type":"json","json_value":"{\"a\":1}"}},
     {"group":"app","key":"showcase","value":{"type":"string","str_value":"{{literal}} {port} {enabled} {meta} {tags}"}},
     {"group":"db","key":"host","value":{"type":"string","str_value":"db.internal"}},
     {"group":"db","key":"url","value":{"type":"string","str_value":"pg://{db/host}:5432/app"}}
   ]}
   ```
   断言：`PUT /draft` 返回 200；可选检查 `GET /branches/dev` 的 `draft` 中 `endpoint` 仍保存原始模板 `"{base_url}:{port}/{path}"`（确认不物化写草稿）。
4. 发布 `r-1`，期望 version=2；断言：
   - `GET /api/v1/projects/interp-demo/branches/dev/config`（AUTH）：`groups.app.endpoint == "http://10.0.0.1:8080/api/v1"`，`groups.db.url == "pg://db.internal:5432/app"`，`groups.app.showcase == "{literal} 8080 true {\"a\":1} x,y"`；
   - `GET /v1/projects/interp-demo/branches/dev/snapshot`（DP_AUTH）同样解析后的值；
   - 渲染四格式（DP_AUTH）：
     - `?format=json` 包含 `"endpoint": "http://10.0.0.1:8080/api/v1"` 且 `password` 为 `***`；
     - `?format=yaml` 包含 `endpoint: http://10.0.0.1:8080/api/v1`；
     - `?format=env` 包含 `ENDPOINT=http://10.0.0.1:8080/api/v1`；
     - `?format=toml` 包含 `endpoint = "http://10.0.0.1:8080/api/v1"`。
   - 管理面 `/api/v1/.../config` 与 `/v1/.../snapshot` 结果一致（写 Python 断言逐字段比较两组 JSON）。
5. 断言**草稿隔离**：修改 `base_url` 草稿为 `http://draft.local` 但不发布，重复读取活动版本仍为 `http://10.0.0.1...`。

#### 场景 B：“最新值”、历史、rollback、灰度

1. 更新 `base_url=http://10.0.0.2` 并发布 `r-2` → version=3（快照只更新目标与模板原文）。断言：
   - 活动版本 `endpoint == "http://10.0.0.2:8080/api/v1"`；
   - `GET .../snapshot?version=2`（或渲染 `/v1/.../config?format=json&version=2`）仍为 `http://10.0.0.1...`；
   - rollback 到 2 生成 version=4，活动输出回到 `http://10.0.0.1...`（原始模板 + 旧目标值）。
2. 灰度：编辑草稿 `path=canary`，`gray-publish`（rule `zone=cn-north-1`）。断言：
   - 带 `X-Dsh-Instance: web-1`、`X-Dsh-Labels: zone=cn-north-1` 的 `/snapshot`：`endpoint == "http://10.0.0.1:8080/canary"`、`gray=true`；
   - 无灰度身份：`endpoint == "http://10.0.0.1:8080/api/v1"`、`gray=false`；
   - `gray-promote` 后所有人读到 canary 值，且灰度 snapshot 已回收。

#### 场景 C：watch / SSE / gRPC 输出联动

1. 后台启动 SSE：`curl -sN -H "Authorization: Bearer $DP_AUTH" "$BASE/v1/projects/interp-demo/branches/dev/watch" > /tmp/interp-watch.out &`。
2. 更新 `base_url=http://10.0.0.3` 并发布（唯一 request_id），等待/轮询 watch 输出。断言事件 `data:` JSON：
   - `changes` 中同时包含 `base_url`（新值）与 `endpoint`（`http://10.0.0.3:8080/...`），证明解析后 diff 触发了联动字段；
   - `changes` 中 secret 字段变化（若发布密码）仍为密文/掩码语义，不出现明文。
3. 重放：`GET /v1/.../watch?after_version=<v_old>` 的事件序列与实时事件对相邻版本的 changes 一致（至少包含 `endpoint` 联动）。
4. gRPC（Python 内联/独立脚本，使用 `sdk/python` 的 `config.v1_pb2(_grpc)` 桩，metadata `authorization: Bearer $DSH_TOKEN`）：
   - `GetConfig`：断言 `groups['app'].items['endpoint']` 字符串为解析值；
   - `GetItem` 取 `app/endpoint` 同样解析；取 `db/password` 断言 masked=true 且值 `***`；
   - `Watch` 以 `after_version` 重放，断言事件 changes 含联动字段。

#### 场景 D：命名空间/歧义/边界格式

1. 结构增加两个组 `g1`、`g2` 都含 `dup` string，`g3` 含 `x` string：
   - `x="{dup}"` 发布应 409 `ERR_PUBLISH_BLOCKED`，detail `interp` 含 `ref_ambiguous` 且列出 `g1/dup`、`g2/dup`；
   - 将 `x` 改为 `"{g1/dup}-{g2/dup}"` 后发布成功，输出为两值拼接。
2. 同组遮蔽：组 `a` 和 `b` 都有 `host`，组 `a` 的 `endpoint="{host}"` 命中 `a/host`；组 `c`（自身无 host）写 `"{a/host}"` 命中 a。
3. 大小写：`base_url` 存在，发布 `"{BASE_URL}"` 应 409（`ref_not_found`），错误信息含 `BASE_URL`。
4. 边界语法：
   - 保存草稿 `"{port} {}"` → 422 `ERR_VALIDATION`（`tpl_syntax`）；
   - 保存草稿 `"{port} {unclosed"` → 422；
   - 保存/发布 `"{{literal}}"`（单独无合法 ref）→ 保持字面量 `{{literal}}`；
   - `"{port} {{}}"` → 输出 `8080 {}`；
   - 旧数据兼容：保存并发布 `'{"interval":30,"path":"/healthz"}'` 作为 string，输出逐字节原样且不报错。

#### 场景 E：图错误与限制（发布拦截、不产生版本）

1. 自引用：`a="{a}"` → 409，`interp[].code == "ref_cycle"`，`path == [".../a",".../a"]`；断言 `active_version` 未增加、无新版本记录。
2. 二元环 `a="{b}"`、`b="{a}"` → 409，环路径确定性（从最小 `group/key` 起始）。
3. 悬挂：`x="{missing}"` → 409 `ref_not_found`。
4. `Warn` 模式（如需可单独启动 `--publish-policy warn` 的实例或在脚本中另起进程）：
   - 发布悬挂/环/secret 引用可成功，响应 `warnings` 非空、审计 detail 记录；
   - 读取时非法引用保留原字面 token（如 `{missing}`），进程不 500；
   - 引用 secret 的 Warn 发布：输出中该字段永远不含明文（仅 `{password}` 或 token），`/v1/.../config` 数据面 token 解密只返回真正 secret 字段。
5. 深度/大小限制（可用生成脚本批量建链）：
   - 33 层链 `k0="{k1}" ... k32="{k33}"` → 409 `limit_depth`（或单元测试覆盖即可，e2e 至少验 3 层可解析与 40 层拦截）；
   - 单值输出超 256KiB：用两个 64KiB 值交叉引用膨胀（参考单元测试）→ 409 `limit_output_size`；e2e 可选轻量版本。
6. 共享绑定类型/secret：绑定 secret 共享项到 secret 项目字段，再让 string 字段引用该字段 → 409 `ref_secret_forbidden`，响应与日志都不含该 secret 明文。

#### 场景 F：共享字段（Auto / Manual 级联）

1. 共享库创建 `SHARED_HOST` string `shared.example.com` 并发布（`/api/v1/shared` + `shared/publish`）。
2. 结构增加 `app` 下 `shared_host`（string，`shared:true`）、`public_url`（string）；发布结构。
3. dev 草稿绑定 `app/shared_host -> SHARED_HOST`，`public_url = "https://{shared_host}/health"`，发布 → 输出 `https://shared.example.com/health`。
4. Auto 模式：更新共享项为 `shared2.example.com` 发布 → 自动产生 `SharedCascade` 新版本；断言活动输出 `https://shared2.example.com/health`，旧版本仍为 `shared.example.com`。
5. Manual 模式（另一 dev-single 或用 CLI 的 manual 模式/服务配置）：共享项更新发布后**不**产生分支版本，活动输出仍为旧值；再次对 dev 执行 `Publish`（草稿或 bindings_dirty 触发）后物化新值并输出新 URL。
6. 悬空共享绑定：解除绑定后不发布直接读仍是旧版本；若删除共享项被引用则既有 409 拦截（保持现有行为）。

#### 场景 G：Secret 掩码/解密/审计

使用带主密钥的实例（参考 `api-surface-test.sh` 的 `--master-key-file`）或独立小节：
1. `db/password` secret 值取 `s3cret-value`；`app/leak = "{password}"`（同组? 若 `db/leak` 用 `"{db/password}"`）发布 Block → 409，响应/服务日志 `/tmp/dsh-interp.log` 中不得出现 `s3cret-value`。
2. 正常配置：`/api/v1/.../config` 默认 `password == "***"`；`reveal=true` 后为 `s3cret-value` 且产生 `config_reveal` 审计；`/v1/.../snapshot` 恒 `***`；`/v1/.../config` 项目 token 默认解密真值并审计；gRPC `GetConfig` masked=true 值 `***`。
3. 断言模板字符串字段中未出现 `s3cret-value`，审计详情不含 secret 明文。

#### 场景 H：草稿预览（若实现 P1）

`POST /api/v1/projects/interp-demo/branches/dev/draft-preview`（或预览参数）带草稿 `base_url=http://preview.local`，断言返回 `endpoint=http://preview.local:8080/...`，且活动版本 `active_version` 不增加、`GET .../config` 仍为旧值；无会话/无权 reveal 仍按现有 401/403 规则。

#### 场景 I：清理与退出校验

- 所有断言通过后输出 `ALL FIELD INTERPOLATION E2E OK`；trap 杀进程。
- 检查服务日志无 panic/ERROR（按既有脚本惯例）。

### 8.3 单测用例清单（core）

- `interp::syntax`：激活/不激活表、`{{`/`}}`、`{}`、未闭合、空白、非法字符、Unicode 字面量、长度边界、`{group/key}` 解析。
- `interp::graph`：局部优先、跨组唯一、跨组歧义、限定、大小写、自引用、2/3 环、环路径确定性、悬挂、secret 目标、深度 32/33、refs 256/257、输出大小边界、快照总大小。
- `interp::resolve`：全部类型转字符串（含 float `-0.0`/NaN 拒绝、json 紧凑化、数组 join）、多跳、重复引用记忆化、Warn 兜底保留 token、诊断排序稳定。
- `interp::cache`：命中/未命中、LRU 淘汰、字节上限、`resolver_version` 变化失效、不同 gray/version 不串。
- `state`：`raw snapshot 存储模板，get_config 返回解析值`、发布成功/Block/Warn、更新目标后新版本输出变化且旧版本不变、rollback、gray、structure publish 使目标变 secret 被拦截、共享 Auto/Manual、watch changes 包含联动字段、`restore_stream` 后缓存清空、无模板旧快照行为不变。
- `dsh-api`：snapshot/admin/render/gRPC 各入口同一快照输出一致；secret 掩码与 reveal 审计；watch 重放与实时 changes 一致。

### 8.4 SDK 覆盖

- 现有三语言测试（`sdk/ts`、`sdk/go`、`sdk/python`）增加一个模板项目断言：`getConfig`/`GetConfig` 返回解析后的 `endpoint`；`watch` 收到目标字段变更事件时同时更新/包含联动字段。可不改 SDK 源码，仅改测试脚本（`sdk/*/test.*`、`grpc-test.*`）新增场景；在 CI 的 `sdk` job 运行。

### 8.5 UI 覆盖（可选）

`scripts/ui-e2e-interpolation.js`（参考现有 `ui-e2e-*.js` 模式）：
- 草稿页输入 `{base_url}:{port}` 保存成功；输入 `{port} {}` 保存弹错误提示；
- 预览弹窗（`/v1/.../config`）显示解析结果；
- 发布循环引用失败时错误弹窗展示明细，项目版本数不增加；
- 勾选明文显示 secret 仍只解密 secret 字段，模板字段不泄漏。

### 8.6 集群/确定性验证

- 扩展 `scripts/cluster-demo.sh` 或新增片段：3 节点建群后发布含模板配置，分别向 leader/follower 读 `/snapshot` 断言完全一致；向 follower 读经转发同样一致；
- 通过管理快照/存储检查（或单测）确认持久化快照中是原始模板字符串而非解析结果；
- 重启节点/快照安装后重新读取结果一致；历史版本 `version=N` 在重启前后一致。

### 8.7 CI 门禁

在现有 `.github/workflows/ci.yml` 基础上：

1. `lint`：`cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features -- -D warnings`（新模块无警告）。
2. `unit`：`cargo test --workspace`（含全部 interp/state/api 单测）。
3. `contract`：`./scripts/check-contracts.sh`（若仅描述改动必然通过；若新增 draft-preview 同步 openapi 并加 schema 存在断言）。
4. 新增 `e2e` step/job（或并入现有 sdk/e2e job）：
   ```yaml
   - name: field interpolation e2e
     env:
       BIN: ${{ github.workspace }}/server/target/debug/defing
     run: ./scripts/field-interpolation-e2e.sh
   ```
   在该 job 先 `cargo build -p dsh-cli`（或 `cargo build --workspace`）。
5. `sdk`：现有 `scripts/sdk-contract-test.sh`、`scripts/sdk-grpc-contract-test.sh` 扩展模板场景并通过。
6. 可选 `cluster`：扩展 raft 测试中包含模板发布与快照恢复的确定性测试。

---

## 9. 风险与工作量预估

### 9.1 主要风险与缓解

| 风险 | 说明 | 缓解 |
|---|---|---|
| 旧数据花括号误判 | 旧字符串可能含 `{...}` | 采用 1.2 激活式规则：无合法 ref 即字面量；大量兼容单测/老 demo 回归 |
| 滚动升级不一致 | 旧节点输出原始模板 | 文档/发布门禁要求全集群升级后再使用模板；可选在发布时校验集群版本 |
| watch 增量不一致 | 只 diff 原始快照会漏引用字段 | 事件与重放都用解析后快照 diff；e2e 专项断言 |
| Warn 模式未解析值 | 输出保留字面 token 可能不符合业务 | 默认 Block；Warn 仅显式开启并在响应/审计告警；文档明确 |
| 缓存与新鲜度误解 | Manual 共享更新不会改输出 | 明确版本级“最新值”语义；缓存键含版本与 resolver_version；文档/测试覆盖 |
| Secret 间接泄漏 | 引用 secret 拼入字符串 | 发布校验硬拒 + 解析器不接触解密 + Warn 兜底不展开 + 输出层审计/掩码回归 |
| 性能/大图 | 每次读取解析大配置 | 版本级缓存 + 输出大小/深度限制 + 发布期预校验；缓存有界防内存膨胀 |
| 复杂度 | Rust 核心解析/图/缓存新模块 | 纯函数 + 大量表驱动单测；状态机只做挂接；e2e 覆盖所有出口 |

### 9.2 工作量预估（1 名熟悉 Rust 仓库的工程师）

| 工作项 | 预估 |
|---|---|
| `interp` 语法/图/解析/缓存模块 + 单测 | 2.5–3.5 人日 |
| `dsh-core/state.rs` 集成（草稿校验、发布校验、事件 diff、读取解析、缓存生命周期、结构/共享校验） | 2.5–3 人日 |
| `dsh-api`/gRPC watch 重放与可选 draft-preview、Admin UI 小改 | 1.5–2 人日 |
| e2e 脚本（`field-interpolation-e2e.sh` + gRPC 断言）+ CI、文档 | 1.5–2 人日 |
| 回归/性能/集群确定性验证与评审修订 | 1–2 人日 |
| **合计** | **约 9–12.5 人日**（不含多方案评审等待） |

### 9.3 未选/延后项

- 不持久化依赖图 manifest：图由版本快照按需重建并缓存，避免 schema/存储迁移；如未来需跨项目引用再考虑 manifest。
- 不支持 `{shared:KEY}` 直接引用与共享项模板：保持绑定模型与权限边界。
- 不提供逐项解析开关（全项目统一遵循本规则）；如客户需要禁用可后续在项目级增加策略字段。
