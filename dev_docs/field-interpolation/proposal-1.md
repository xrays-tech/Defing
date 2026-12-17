# 方案 1：发布时物化派（快照固化解析结果）

> 镜头定位：在**发布（含灰度发布/共享级联）时**完成 `{field}` 引用解析，把最终字符串写入不可变快照；读取/渲染/gRPC/SDK 全部零改动。重点解决共享级联、回滚、灰度下「引用结果与源值一致」的问题。

## 1. 核心取舍与总体流程

### 1.1 一句话方案

- 新增纯函数解析器 `dsh-core/src/interpolate.rs`：输入「结构 + 分支生效值表（raw 文本）+ 已发布共享项」，输出「解析后快照 + 稀疏原始模板层 raw map + 告警/错误」。
- `materialize_resolved` 在**发布时**调用解析器；`apply_publish` / `apply_gray_publish` / `apply_shared_publish(Auto)` 共用同一物化入口。
- 快照中只存解析后的最终值（与现状完全同形），因此 `get_config` / `get_config_resolved` / `/snapshot` / `/api/.../config` / `/config` 四格式 / gRPC / SSE / Admin / SDK 全部天然一致，无需在任何读取路径重复解析。
- 为了让「共享 Auto 级联 / 回滚后再次级联 / 灰度转正」能重新计算，**版本额外持久化一份稀疏 raw 模板层**（仅保存 raw 中含 `{` 或 `}` 的 string 项），不动 `ConfigSnapshot` 与 `Value` 的对外形状。

### 1.2 为什么选发布时物化

| 维度 | 结论 |
|---|---|
| 输出一致性 | 所有输出入口读同一份已解析快照，不存在各端解析行为漂移 |
| 安全 | 解析完全在状态机 apply 内、不接触 cipher；**禁止引用 secret**，明文不会因模板嵌入快照 |
| 确定性/Raft | 解析只依赖 apply 时的状态机数据（结构、草稿、共享已发布值），不读墙钟/请求/IO，可复现 |
| 历史/回滚 | 历史版本即当时发布结果，回滚恢复「当时输出」，不会因今天源值变化而漂移 |
| 共享级联 | Auto 级联改为「重算受影响分支整份快照」而非只替换单个 key，保证引用它的字符串同步更新 |
| 代价 | 需要新增 raw 模板层持久化与迁移兼容规则；「最新值」= 最近一次物化版本（而非实时读取） |

### 1.3 「最新值」语义定义（明确回答 Q2）

- **草稿**：保存草稿不改任何已发布输出；预览接口按「当前草稿 + 已发布共享」临时物化展示（不落版本）。
- **已发布版本**：不可变。改源字段必须再发布（普通发布或共享 Auto 级联产生新版本）。客户端读到的永远是某个完整一致的已物化版本。
- **历史版本**：固定为当时发布时的解析结果；不随当前源字段/共享项变化。
- **回滚**：复制目标历史版本的 resolved 快照**与 raw 模板层**生成新版本；回滚后输出等于目标历史版本当时输出（不重新求值）。回滚之后若共享项 Auto 级联，则基于「回滚恢复的 raw 模板 + 当前共享值」重算新版本（这是新事件，不修改回滚版本）。
- **灰度**：灰度发布时物化到 gray 快照（含 gray raw 层）；灰度客户端读解析后的灰度结果。共享 Auto 级联同时刷新活跃灰度快照（见 §4.4）。
- **共享项更新**：
  - Auto：共享发布命令内同步重算所有绑定该共享项的分支（整份快照重算），版本推进并产生 `SharedCascade` 事件；`string` 共享项自身可含模板，按**各消费分支的命名空间**解析。
  - Manual：只更新共享版本，不动物化快照；绑定分支下一次发布时用最新共享值物化。已发布快照在 Manual 下不会“跟着变”，与现有语义一致。
- **跨项目引用**：不支持。命名空间限定「本分支可见字段」；共享项只能通过绑定后的 item 键被引用（§2）。
- **admin 预览**：新增只读 `preview` 端点，按当前草稿物化并返回结果/错误，不写状态机；secret 恒掩码。

## 2. 语法与作用域（Q1）

### 2.1 参与解析的源字段（模板宿主）

仅 **string 类型**的「可写字符串值」参与模板解析：

| 来源 | 是否解析 | 说明 |
|---|---|---|
| 本地 `string` item（草稿/已发布 raw） | 是 | 需求「字符串类型填写的字段」 |
| 绑定共享项的 `string` item（共享值为 string，raw 可含模板） | 是 | 在**消费分支上下文**解析；同一共享模板在不同项目/分支可得到不同结果 |
| `secret` / `int` / `float` / `bool` / `json` / `array` item 值本身 | 否 | 只作为**被引用目标**，不做模板解析；JSON 内字符串不解析（避免 JSON 转义与类型歧义） |
| 共享项本身（未绑定到当前分支） | 否 | 不直接出现在当前分支命名空间，不可被 `{key}` 访问 |

> 共享项按 `shared_bindings` 绑入本分支后，以「该 item 的 group/key」进入命名空间；绑定关系不变时，共享项 key 本身**不是**额外命名空间（避免无绑定全局耦合与级联面扩大）。

### 2.2 引用语法

- 引用形式：`{name}`；`name` 为：
  - **裸名**：`[A-Za-z0-9._-]{1,128}`（与 `valid_key_name` 一致），大小写敏感；
  - **限定名**：`group/key`，其中 group、key 均满足 `valid_key_name`（合法 name 字符集不含 `/`，故分隔无歧义）。
- 解析算法（左到右单遍扫描，不递归解析替换结果）：
  1. `{{` → 输出字面量 `{`；
  2. `}}` → 输出字面量 `}`；
  3. `{`（非 `{{`）开始引用，读到下一个 `}`；内容必须非空且符合 name 语法；否则语法错误；
  4. 不在引用中的 `}` 按字面量输出（单个 `}` 无需转义；但 `}}` 会折叠成一个 `}`，需要输出两个连续 `}` 时写 `}}}}`，文档明示）；
  5. `{{{X}}}`：`{{`→`{` + `{X}`→引用 + `}}`→`}` = `{值}`。
- 错误类别（可给行列偏移，便于 UI 提示）：
  - `empty-ref`：`{}`；
  - `unclosed-ref`：`{foo` 到结尾无 `}`；
  - `invalid-ref-name`：内容含非法字符/含空白/超 128 字节；
  - `undefined-ref`：目标不存在于本分支结构或没有值；
  - `ambiguous-ref`：裸名在多个 group 命中（提示改用 `{group/key}`）；
  - `secret-ref`：目标 item 类型为 secret（本地或绑定共享 secret）；
  - `cycle`：自引用或环；
  - `too-deep` / `too-many-refs` / `expanded-too-large`：限额错误。

### 2.3 命名空间与冲突规则

- 命名空间 = 当前分支结构中所有 item 槽位 `(group, key)`（本地项 + 绑定共享项）。
- **裸名唯一性**：在全部 group 中搜索 key；恰好 1 个命中 → 解析到该 item；0 个 → `undefined-ref`；≥2 个 → `ambiguous-ref`，必须写 `{group/key}`。
- **限定名**：精确 `(group, key)`；不存在或该 item 无值 → `undefined-ref`。
- **共享同名**：共享值绑到 item 的槽位后，与本地项共享同一唯一性规则；共享库 key 不进入命名空间，因此不会与本地字段名冲突。
- **未设置值的目标**：结构里存在但生效值表无该项（例如非必填未填）→ `undefined-ref`（错误信息注明 target unset）；不把空串当值。
- **目标为共享项自身模板/引用**：先递归解析目标（若目标也是模板），再替换；因此支持多跳/嵌套；依赖图包含共享绑定的 string 项。

### 2.4 兼容与转义注意

- **旧快照不回溯解析**：升级前已发布版本没有 raw 层，读取/回滚/级联时一律把已有字符串视为**字面量**，不会因为其中含有 `{x}` 被重新解释（防旧数据语义突变）。
- 新发布/编辑的 string 值进入解析：若旧草稿字符串含 `{xxx}` 字面量，需要按新语法转义为 `{{xxx}}`（发布报错会提示偏移与转义方法）。

## 3. 引用目标值类型转换与 secret 安全（Q3）

### 3.1 转换表（目标 → 插入字符串）

| 目标类型 | 转换规则 |
|---|---|
| string | 使用其**解析后的值**原样插入（不再二次扫描其中花括号） |
| int | 十进制有符号整数，如 `-42` |
| float | 有限值：输出最短可往返表示（serde_json/ryu 规则）；NaN/±Inf 拒绝（`invalid-float`） |
| bool | `true` / `false` |
| json | 解析后以紧凑规范 JSON 输出（`serde_json::to_string`，对象键序由 serde_json 规则确定；解析失败理论上已被 validator 拦截，仍防御报错） |
| array | 各元素按字符串原样以 `,` 连接（与 `.env` 现有数组渲染一致）；元素内逗号不转义（文档明示） |
| secret | **禁止引用**：`secret-ref` 错误；不进入任何字符串展开 |

### 3.2 secret 策略

- 状态机 apply 无法访问 cipher（设计约束：apply 无节点密钥），因此**根本不在物化解密 secret**；且「把 secret 嵌入字符串」会绕过现有逐字段掩码/`***`/`reveal` 审计模型。
- 禁止策略覆盖：
  - 模板引用本地 secret item、或引用绑定到 secret 共享项的槽位 → 解析期错误；
  - secret 共享项值中即使写了 `{...}` 也不解析（ty=secret 非 string 宿主）；
  - raw 层、快照、事件、错误消息、审计 detail **不包含任何 secret 明文**；错误只报 `group/key` 与引用名，不回显被引用值；
  - 现有 `/snapshot`、gRPC 恒 `***`；`/config` reveal 审计不变；本次不新增解密面。
- 后续若要支持「secret 拼接」，应作为独立能力（读取端按权限解密并整体标密），不在本方案范围。

## 4. 图算法、物化与一致性（Q4 前半 + 关键流程）

### 4.1 解析核心（`interpolate.rs` 纯函数）

```rust
pub struct TemplateLayer {              // 稀疏 raw 层：仅含 raw 中出现 { 或 } 的 string 项
    pub templates: BTreeMap<String, BTreeMap<String, String>>, // group -> key -> raw
}

pub struct ResolveInput<'a> {
    pub structure: &'a Structure,
    pub values: &'a SnapshotMap,        // 生效值（本地草稿/旧快照 + 共享物化）
    pub raw: &'a TemplateLayer,         // 本次待解析 raw（发布时由草稿/共享构造）
    pub shared_keys: &'a BTreeMap<(String, String), String>, // (group,key)->shared key
}

pub struct ResolveOutput {
    pub values: SnapshotMap,
    pub raw: TemplateLayer,
    pub warnings: Vec<String>,
}

pub fn resolve(input: &ResolveInput, policy: PublishPolicy) -> Result<ResolveOutput, Vec<InterpError>>;
```

算法：

1. **构建命名空间表**：按结构 groups/items 排序（BTreeMap）收集 `(group,key) -> (ty, value, is_shared)`；值来自传入生效值。建立 `bare_name -> Vec<(group,key)>` 索引。
2. **解析模板 AST**：对每个 raw 非空且含花括号的 string 槽位解析为 token 列表；字符串 raw 来自草稿或共享发布值（共享 string 项 raw 取共享库当前值）。
3. **建依赖图**：token 中的引用按 §2.3 解析到目标槽位；目标必须有值且非 secret；错误按 `(group,key,offset)` 排序收集。
4. **环与深度检测**：DFS 三色标记（按 group/key 字典序启动与遍历边，确定性）；自引用直接 `cycle`；最大链深 `MAX_REF_DEPTH = 16`（超限 `too-deep`）；单条字符串引用 token 上限 `MAX_REFS_PER_VALUE = 256`。
5. **拓扑求值**：目标先求值；把目标解析后的值按 §3.1 转字符串并拼接；**不重新解析插入文本**（防注入/二次展开）。每条输出 `len() <= MAX_VALUE_BYTES (64KiB)`，否则 `expanded-too-large`；raw 本身仍受 64KiB 限制。总展开字符预算按分支 `MAX_EXPANSION_TOTAL_BYTES = 4 MiB`（防指数膨胀），超出整体报错。
6. 输出 `values`（仅替换 string 项为解析结果；其他类型保持原值）与 `raw`（仅模板项；非模板项 raw 层省略，等价于 raw=resolved 字面量，级联时不需要重解析）。结果全 BTree 有序，错误/告警顺序确定。

### 4.2 raw 模板层持久化（新增状态键）

- `keys.rs` 新增：
  - `raw_snapshot_key(project, branch, version)` → `p/{p}/b/{b}/raw/{v}`（新前缀，明确避开 `v/` 与 `/snap`/`/diff` 扫描）；
  - `gray_raw_key(project, branch, seq)` → `p/{p}/b/{b}/gray-raw/{seq}`。
- 值形状：`TemplateLayer`（serde JSON，`#[serde(default)]`）。
- 写入时机：`write_version_snapshot` 旁同步写 raw 层（普通发布/结构发布/回滚/灰度转正/级联）；灰度发布写 gray raw；失败/裁剪同步删（`prune_versions` 删 raw snap；gray abort/回收删 gray raw）。
- 旧版本无 raw 键：读回 `TemplateLayer::default()`，其快照字符串一律按字面量处理（不重解析）。这同时是升级兼容策略。

### 4.3 各路径物化流程

#### A. 普通发布 `apply_publish`

1. `old` 快照 + 旧 raw 层（供 secret 沿用与 diff）。
2. 构建草稿 raw 层：草稿中 string 项的 raw = 草稿字符串（含字面量）；沿用旧快照的 secret item 不属于模板。
3. 共享补全：按 `shared_bindings` 从共享库取已发布共享项值；若 item.ty == String，raw 取共享值字符串（可含模板），resolved 初始值待解析；非 string 直接用值。
4. 调 `resolve`。**Block**：任一错误 → `Error::publish_blocked({"errors":[...]})`（409，复用现有形状）；**Warn**：不阻断，保留错误项 raw 原文不展开，告警返回并进审计（见 §4.5）。
5. 写快照（原有 full/diff checkpoint 逻辑）+ 写 `raw_snapshot_key(vno)`；清草稿、推进版本，事件 changes 为解析后 diff。

> 说明：与现实现一致，非 secret 值以草稿为完整来源，secret 未改则沿用旧密文；本方案不改变草稿合并语义，只在其上加解析步骤。

#### B. 灰度发布 `apply_gray_publish`

与普通发布共用 `materialize_resolved`（含 policy），额外写 `gray_raw_key(seq)`；事件 `gray=true` 不变。回收旧 gray 快照时同步删旧 gray raw。

#### C. 灰度转正 `apply_gray_promote`

把 gray 快照写入 v 快照时，同时复制 gray raw 到 `raw_snapshot_key(vno)`；删 gray raw。

#### D. 灰度下量 `apply_gray_abort`

删 gray raw。

#### E. 回滚 `apply_rollback`

- 新版本快照 = 目标版本快照（现状）；
- 同时读目标版本 raw 层写入新版本 raw 键；旧版本无 raw → 空层（字面量语义）；
- **不重新解析**；输出与目标历史版本严格一致。

#### F. 共享发布 `apply_shared_publish`

- Manual：现状，只更新共享库；分支不动。
- Auto：先完成共享项写入；对 `shared_usage(key)` 命中的每个分支做**整分支重算**：
  1. 取分支 active 版本快照 + active raw 层；
  2. 用最新共享库值替换绑定槽位（string 项：raw=新共享值字符串；非 string：直接值）；非共享项 raw 取 active raw 层中的模板或快照字面量；
  3. 调 `resolve`（同 policy 判定）；
  4. 成功：生成新版本（快照 + raw 层、事件 `SharedCascade`，沿用现有 `cascade_to_branch` 形状，但快照是整份重算结果而非只替换一 key）；
  5. **失败策略**：`Block` → 整个 `SharedPublish` 返回 `publish_blocked`（apply pending 缓冲整体不落盘，共享版本也不更新，保证「共享库 + 级联分支」原子一致）；`Warn` → 共享库照常更新，失败分支不推进版本、保留旧快照，并写告警（返回给 API + 审计）。
  6. 幂等 `request_id` 逻辑沿用；共享发布重放确定性：结果只依赖状态机内共享值/分支快照/raw，不依赖请求。
- 多个项目分支引用同一共享项且各自模板语义不同：各分支独立解析；某分支失败按上述策略处理。

#### G. 结构发布 `apply_publish_structure`

- 结构发布仍不改变快照值；但把 active raw 层原样复制到新版本 raw 键（保持后续级联能力）。
- 增加**前向校验**：用新结构 + 各分支 active 值/raw 做依赖图校验（不重算值，仅查语法/目标存在/非 secret/环/歧义）：
  - 删除或改类型/改为 shared/删除共享绑定导致模板引用悬空 → 按 `PublishStructure` 的 policy：Block 拒绝结构发布（`publish_blocked`，detail 列出 branch/item/ref）；Warn 允许，记录告警；后续级联/发布时仍按拦截策略处理。
  - 已有 resolved 值不受影响（结构发布版本值不变语义保持）。

#### H. 读取路径（零解析）

`get_config` / `get_config_resolved` / 灰度 `gray_snapshot_of` / `/snapshot` / `/api/.../config` / `/v1/.../config` 渲染 / gRPC / watch 重放全部继续只读快照；不调用 interpolate。**读取兜底**：即使遇到异常 raw 残留（如 Warn 保留原文），按原字符串输出，不再解析、不报 500。

### 4.4 共享 Auto 级联与灰度快照一致性

- 现有 `cascade_to_branch` 只更新 active。新实现中，Auto 级联除重算 active 外，若分支 `gray_seq > 0` 且存在 gray raw（或无 raw 的旧灰度快照），也按同一共享更新重算活跃灰度快照并原地覆盖 `gray-snap/{seq}`（序号不变，灰度客户端下一次 snapshot 读到新一致结果）；失败按同一 policy 处理。若不重算灰度，灰度客户端会与新稳定版出现「同一共享项两个值」的分裂，本方案明确消除。

### 4.5 校验放在哪里 / Block vs Warn

| 阶段 | 行为 | 说明 |
|---|---|---|
| 草稿保存 `DraftUpdate` / UI 输入 | 仅做**语法级**即时提示（可前端/预览返回），不硬拦截保存（允许暂存半成品） | 不改变现有保存契约 |
| 预览 `POST /api/v1/projects/{p}/branches/{b}/preview` | 用当前草稿 + 已发布共享做完整物化，返回解析结果（secret 掩码）+ errors + warnings；不落库 | 给 UI「发布前检查」；纯读，无 reveal |
| 发布/灰度发布 `Publish` / `GrayPublish` | **权威拦截点**。Block：任一错误 409；Warn：保留错误字符串原文并返回 warnings | 策略在命令/publish config 中，保持 Raft 确定性 |
| 共享发布 Auto | 级联前/中校验受影响分支；Block 整体失败（原子），Warn 跳过失败分支并告警 | 见 §4.3 F |
| 结构发布 | 前向依赖校验；Block/Warn 依 policy | 见 §4.3 G |
| 读取 | **不校验、不解析**，保证读可用 | 已发布快照始终可读 |

Warn 语义澄清：Warn 下**不替换**出错字符串（保持 raw 原文，raw 层保留模板），这样不会产生「半展开/空串」的不可逆坏数据；修复草稿后重新发布即可。

警告如何返回：`PublishOutcome` 增加 `warnings` 直接来自状态机结果（现实现是在 API/服务侧二次验证草稿，需改为随 apply 结果透传）；`apply_publish` 返回事件时可扩展内部返回值携带 warnings（保持命令/事件 wire 兼容）。`SharedPublish`/结构发布照此透传。

## 5. 演进、兼容、性能与落地影响（Q5）

### 5.1 存储格式与契约

- `ConfigSnapshot` / `Value` / `PublishEvent` / proto `config.v1` / gRPC：**零变更**，SDK 无需发版。
- `api/openapi.v1.yaml`：新增 preview 路径；在 publish/gray-publish/shared publish 409 描述补充 `errors` 结构说明（已有拼接 detail 习惯可保持）；`/config`、`/snapshot` 描述补充「字符串引用已在发布时物化」。
- `schema/storage.v1.schema.json`：新增 `TemplateLayer` $def（可选/新键），`BranchState` 不变（raw 层不放入 BranchState，避免每次发布放大分支状态写）。
- `proto/config.v1.proto`：无变更。
- `scripts/check-contracts.sh`：无需新逻辑（必要时仅在 schema 校验加入 `TemplateLayer` 存在性检查，但注意该脚本只校验已有 $defs 列表，不强制新增；如加入需同步脚本）。

### 5.2 旧数据/旧版本兼容

- 升级后旧版本无 raw 键：`snapshot_of` 照常工作；回滚/级联按空 raw 处理（全部字面量）。新版本只会为新发布写入 raw。
- 旧客户端（不写新字段）：无影响；新命令/事件形状不变。
- Raft 日志兼容：未新增 Command 变体（仅行为变更，使用现有 Publish/PublishStructure/SharedPublish 字段）；旧节点反序列化不受影响；但**混跑集群**期间新逻辑不会在旧节点执行 diff 结果——升级纪律同现有版本，建议全集群升级后启用（记录在文档/发布说明）。
- Raft apply 确定性：解析纯函数、数据全来自状态机（结构/草稿/共享已发布）；**apply 不读 cipher、不读墙钟、不 IO、不读请求**；JSON 紧凑化/浮点格式化使用确定性库规则；排序全用 BTree/字典序；错误顺序固定。API 侧 preview 才可读 cipher 做掩码（只用于返回展示，不写状态机）。
- 快照安装/恢复：新增 raw 键随现有 KV dump/restore/分页复制自动带上；restore 校验无特殊处理；`prune_versions` 需同步清理 raw 键，避免泄漏存储。

### 5.3 性能与容量

- 发布时解析：O(items + refs + 展开字节)；限额（10k items、64KiB/项、4MiB/分支展开总预算）下可接受；共享 Auto 级联按受影响分支数 × 分支解析成本（现有 `shared_usage` 本身已是全项目扫描，复杂度同一量级）。
- 存储：raw 层仅存含括号的 string 模板（稀疏），通常几十字节/项；最坏受每版本快照大小同阶限制；checkpoint/diff 逻辑保持，raw 随版本裁剪。
- 读路径性能：零额外开销（与现状完全一致）；没有读时解析缓存失效问题。
- 写放大：普通发布多一次 raw 键写入（仅当存在模板项时写入；无模板可跳过写/写空并依赖缺省）。

### 5.4 Admin UI 交互

- 草稿页 string 输入框：占位/帮助文案提示 `{field}` 语法、转义 `{{ }}`、`group/key` 限定与 secret 不可引用；输入时轻量语法高亮/提示（可选）。
- 草稿页新增「预览装配」按钮 → 调 preview 端点，展示解析结果与错误/告警列表；发布/灰度发布/共享发布失败时错误面板展开 detail.errors（按 branch/item/ref 展示）。
- 共享库编辑 string 值：提示可含模板，在消费分支上下文解析；类型/secret 说明不引用 secret。
- 结构页删除/改类型被引用字段：结构发布告警/错误提示关联引用位置。
- 共享配置页：共享发布 Auto 失败/告警展示受影响分支列表。

### 5.5 文件级改动清单

| 文件 | 改动 |
|---|---|
| `server/crates/dsh-core/src/interpolate.rs`（新增） | 语法解析、命名空间/依赖图/环检测、类型转换、限额、错误类型、单测 |
| `server/crates/dsh-core/src/lib.rs` | 导出 `interpolate` 模块 |
| `server/crates/dsh-core/src/model.rs` | `TemplateLayer`（或类型别名）与 serde 默认；`VersionRecord` 不动 |
| `server/crates/dsh-core/src/keys.rs` | `raw_snapshot_key`、`gray_raw_key` |
| `server/crates/dsh-core/src/state.rs` | `materialize_resolved` 接入解析与 raw 层；`apply_publish` / `apply_gray_publish` / `apply_gray_promote` / `apply_gray_abort` / `apply_rollback` / `apply_shared_publish` / `cascade_to_branch` / `apply_publish_structure` / `prune_versions` / `write_version_snapshot`；新增 `preview_branch` 读接口；raw 读写辅助 |
| `server/crates/dsh-core/src/validator.rs` | 可选：复用 `valid_key_name` 做 ref name 校验（或全在 interpolate）；不改现有 validate 语义 |
| `server/crates/dsh-publish/src/lib.rs` | publish/gray/publish-structure/shared 调用透传 warnings；preview 服务方法；维护 policy 处理 |
| `server/crates/dsh-api/src/lib.rs` | 新增 preview 路由/handler（读锁、线性读门控、secret 掩码）；publish 响应 warnings 来源调整；无读取路径解析改动 |
| `server/crates/dsh-api/src/grpc.rs` | 不改逻辑；补充测试确认字符串引用结果 + secret 掩码 |
| `server/crates/dsh-api/admin/app.js`（+ index.html/styles.css 少量） | preview 按钮、错误/告警展示、语法提示 |
| `api/openapi.v1.yaml`、`schema/storage.v1.schema.json` | preview 路径/409 detail 描述；`TemplateLayer` $def |
| `docs/03-structure.md` / 新增 `docs/10-interpolation.md`、`docs/06-shared.md` | 语法、转义、作用域、secret 禁止、最新值语义、共享级联/回滚说明 |
| `scripts/interpolation-demo.sh`（新增）、`.github/workflows/ci.yml` | e2e 脚本并接入 CI（与 dev-single-demo/gray-demo 并列） |
| `sdk/{ts,go,python}` 测试/示例（不改协议） | 增加读结果断言用例（可选但有助契约回归） |

## 6. 接口/数据形状

### 6.1 新增预览端点

```
POST /api/v1/projects/{project}/branches/{branch}/preview
Authorization: 管理会话（同 /config 管理面）
Body: { "version": 0 }   // 可选：0=当前草稿+已发布共享；>0=指定已发布版本校验/展示
Resp 200: {
  "project": "...", "branch": "...", "structure_version": 1,
  "groups": { "g": { "k": { "type": "string", "str_value": "http://..." } } }, // secret 恒 "***"
  "errors": [ { "group":"g","key":"k","offset":8,"code":"undefined-ref","ref":"PORT","message":"..." } ],
  "warnings": [ ... ]
}
```

- 纯读：不写状态机、不占 draft_rev、不触发事件/版本；secret 恒掩码（即使管理员也不 reveal，避免扩大解密面；如需要 reveal 复用现有 config 语义另行扩展）。
- `errors` 为结构化字段，publish 的 409 `detail.errors` 仍保持字符串数组兼容（可同时带结构化可选字段，不破坏旧客户端）。

### 6.2 存储键

```
p/{project}/b/{branch}/v/{version}          # 现有：snapshot（full/diff）
p/{project}/b/{branch}/raw/{version}        # 新增：TemplateLayer sparse JSON
p/{project}/b/{branch}/gray-snap/{seq}      # 现有
p/{project}/b/{branch}/gray-raw/{seq}       # 新增：灰度 TemplateLayer
```

`TemplateLayer` JSON 示例：

```json
{ "templates": { "app": { "url": "http://{redis.host}:{redis/port}/{app/path}" } } }
```

（raw 保存作者输入文本，含转义形式；解析结果在快照中。）

## 7. 边界规则表

| 输入案例 | 期望行为 | 类别/说明 |
|---|---|---|
| `http://{host}:{port}/{path}` | 正常替换；目标 string/int 转换 | 基础 |
| `{{host}}` | 输出字面量 `{host}`（不解析） | 转义 |
| `{{{host}}}` | 输出 `{值}` | 组合转义 |
| `}}}}` | 输出 `}}` | 连续转义（左扫规则） |
| 单个 `}` | 字面量 `}` | 合法 |
| `{}` | `empty-ref` 错误 | Block 拒 / Warn 原文+告警 |
| `{host`（未闭合） | `unclosed-ref` | 同上 |
| `{bad name}` / `{a:b}` / `{a/b/c}` / 超 128B | `invalid-ref-name` | 同上 |
| `{host}` 同 key 在 a、b 两组都有 | `ambiguous-ref`，提示 `{a/host}` | 歧义 |
| `{a/host}` 精确命中 | 正常 | 限定 |
| 引用结构不存在 key / 已删除 item / 非必填未填 | `undefined-ref`（target unset） | 阻止发布（Block） |
| 自引用 `url={url}/x` | `cycle` | 阻止 |
| A→B→C→A | `cycle` | 阻止；顺序确定 |
| 链深 17 层 | `too-deep`（限制 16） | 限额 |
| 单值 257 个引用 token | `too-many-refs`（限制 256） | 限额 |
| raw 64KiB 内但展开 > 64KiB | `expanded-too-large` | 限额 |
| 展开总预算 > 4MiB/分支 | `expansion-budget-exceeded` | 限额 |
| 目标 int/float/bool/json/array | 十进制/最短浮点/true-false/紧凑 JSON/逗号连接 | 转换 |
| 目标 float NaN/Inf | `invalid-float` 错误 | 防御 |
| 目标 local secret 或绑定 secret 共享项 | `secret-ref` 错误；不回显值；raw 可保存但发布 Block 拒 | 安全 |
| secret 字段的密文/明文里出现花括号 | 不解析（非 string 宿主） | 安全 |
| 目标 string 的解析结果里含 `{x}` | 原样插入，不二次展开 | 防注入 |
| 共享 string 值含 `{host}`，项目 A/B 分别绑定 | A/B 各自按本分支 host 解析；共享发布 Auto 生成各自新版本 | 共享上下文 |
| 共享项 Manual 发布 | 分支快照不变；下次分支发布取新共享值解析 | 语义 |
| 共享 Auto 发布导致某绑定分支模板悬空（如该分支缺字段） | Block：整个共享发布 409 不落盘；Warn：共享更新、该分支不升版并告警 | 原子/策略 |
| 旧版本（无 raw 层）含字面 `{x}` | 原样只读，不解析 | 兼容 |
| 回滚到含模板的历史版本 | 恢复当时 resolved 值与 raw；不按当前值重算 | 历史 |
| 回滚后再共享 Auto 级联 | 用回滚 raw + 当前共享值重算新版本 | 一致性 |
| 灰度发布/转正/下量 | gray 快照与 raw 层同步；转正写 raw；下量清理 | 灰度 |
| 结构发布会删掉被引用字段 | Block 拒绝结构发布；Warn 允许并告警，后续物化拦截 | 演进 |
| 同名 key 在 .env 渲染 | 保持现有行为（跨组同名重复行/覆盖），文档提示用限定名或改 key；不在渲染层做新语法 | 输出兼容 |
| 幂等重放同 request_id 发布 | 返回已生效版本，不重复解析/版本推进 | 幂等 |

## 8. 风险与工作量

### 8.1 风险

1. **Auto 共享级联跨项目阻断**：Block 策略下某消费分支模板坏掉会让共享发布整体失败；缓解：错误 detail 精确到（项目/分支/字段/引用），文档提示先修复绑定分支，或运维选 Warn 策略；后续可评估「共享发布跳过坏分支 + 告警」的可配置策略。
2. **raw 层新增存储与裁剪遗漏**：裁剪/删除项目分支/gray 回收需同步清理 raw 键，否则泄漏存储且恢复噪音；e2e 加键泄漏检查（K/V dump 计数或复用 prune 测试）。
3. **旧数据字面花括号需转义**：升级后首次编辑旧字符串若含 `{foo}` 会报错/被当作引用；通过旧版本不回溯解析 + 错误提示转义 + 文档降低影响。
4. **「最新值」含义误解**：本方案「最新值」不是读时实时，源字段改动必须重新发布（共享 Auto 例外自动级联）；需在文档/UI 明确说明，避免用户期待实时性。
5. **Strict 语法对合法配置的影响**：某些用户字符串天然含花括号（如 JSON 片段、模板引擎语法）会被要求转义；可通过 Warn 策略/转义缓解。
6. **Warn 下保留 raw 的未解析模板**：UI/消费者可能看到原样 `{foo}`；记录告警并在下次发布修正，不静默产生半展开。

### 8.2 工作量预估（约 7～9 人日）

| 工作包 | 预估 |
|---|---|
| interpolate 模块（解析/依赖图/转换/限额 + 单测） | 1.5～2 d |
| state 集成（raw 层键、发布/灰度/回滚/结构/共享级联/裁剪、preview 读接口） | 2.5～3 d |
| publish 服务 warnings 透传与策略 | 0.5 d |
| API preview 端点 + openapi/schema 契约 | 1 d |
| Admin UI 提示/预览/错误展示 | 1 d |
| shell e2e + SDK 断言 + CI + 文档 | 1.5～2 d |

## 9. 完整 e2e 测试预案

分层原则：**core 单测覆盖语义与图算法；state 单测覆盖物化/回滚/级联/裁剪/确定性；API 测试覆盖预览与鉴权/掩码；shell e2e 覆盖全部输出入口与共享/灰度/回滚链路；SDK 契约覆盖消费端。**

### 9.1 测试分层与场景矩阵

#### A. core 单测（`server/crates/dsh-core/src/interpolate.rs` `#[cfg(test)]`）

用纯函数直接断言，命令：`cargo test -p dsh-core interpolate -- --nocapture`。至少覆盖：

1. 基本替换、多引用、相邻引用、空字符串模板、纯字面量无变化。
2. 转义表（§7 全部）：`{{}}`、`{{{x}}}`、`}}}}`、单 `}`、空引用、未闭合、非法名、长度>128。
3. 类型转换：int 负值、float 最短表示、bool、json 紧凑化、array 逗号、string 原样。
4. 作用域：裸名唯一、跨组同名歧义错误、`group/key` 命中、组名/key 含点号、大小写敏感、不存在 key、存在但未设值。
5. 图：自引用、2 节点环、3 节点环、菱形依赖（不重复展开错误）、链深 16 通过 /17 失败、引用数 256/257、单值展开 64KiB 边界、分支总预算边界。
6. 不二次解析：目标值含 `{x}` 原样保留；转义 raw 解析结果幂等（从 raw 重新解析同一结果）。
7. secret 目标：本地 secret、绑定 secret 共享槽位 → `secret-ref`；错误消息不含密文/明文；非 string 字段（json 等）不解析。
8. 确定性：结构 group/item 插入顺序不同生成等价命名空间时结果/错误顺序一致；重复调用输出字节一致（序列化比较）。
9. Warn 语义（如核心层支持）：错误项保留 raw 原文、warnings 有序。

#### B. state 集成单测（`server/crates/dsh-core/tests/state_machine.rs` 或 `state.rs` tests）

命令：`cargo test -p dsh-core`。

1. 发布物化：结构含 a.host(string) / a.port(int) / a.url(string=`http://{host}:{port}`)；草稿发布后 `get_config` / `snapshot_of` 返回解析后的 url；raw 键存在且只含 url 模板；版本 diff 为解析后值。
2. Block/Warn：悬空引用 Block 返回 `publish_blocked` 且不推进 active、不写快照/raw、草稿保留；Warn 策略版本推进且 raw 原文保留 + warnings 非空。
3. 共享 Auto 级联：共享项 string `base` 发布 v1；项目 A 绑定并在 url 引用；共享更新 v2 含模板；发布共享后 A 版本+1、url 重算、事件 SharedCascade；未绑定项目 B 无新版本；A 模板坏掉时 Block 原子失败（共享版本不更新）；Warn 时 A 不升版。
4. 共享 Manual：共享更新后 A 快照/版本不变；A 下次发布（草稿/绑定变更触发）取新共享值。
5. 回滚：v1→v2 改 host 使 url 变；回滚到 v1 新版本 v3 输出==v1；raw 层随回滚恢复；回滚后共享 Auto 用 v1 raw + 新共享值重算生成 v4。
6. 灰度：灰度发布解析值入库 gray 快照 + gray raw；稳定版不变；灰度转正后 v 快照与 raw 正确；下量/回收清理 gray-raw 键；灰度活跃时共享 Auto 同时刷新 gray 快照值。
7. 结构发布：删除被引用字段 Block 拒绝；Warn 允许；结构发布新版本复制 raw 层；新增字段后发布解析生效。
8. 裁剪：`prune_versions` 保留区间内的 raw 键存在、被裁剪版本 raw 键删除；灰度 raw 不受 v 裁剪影响；快照恢复（dump/restore）带回 raw 键。
9. 旧版本兼容：手工构造无 raw 键的旧快照（含字面 `{host}`），读取原样、回滚原样不解析；对其做 Auto 级联时不把旧字面当模板（除共享新值自身模板）。
10. 确定性：同一命令序列在“两个独立状态机实例”执行得到完全相同的 dump（字节级）；无墙钟/IO 依赖。
11. 幂等：同 request_id 重放不重复解析/不推进版本。

#### C. API 集成/路由测试（`server/crates/dsh-api/src/lib.rs` 单测 + 集成）

命令：`cargo test -p dsh-api`。

1. `POST .../preview`：返回解析结果与结构化 errors；secret 恒 `***`；不推进 draft_rev/版本；无会话 401；PA 仅能 preview 本项目（403 其他项目）。
2. `GET /v1/.../snapshot`（数据面 token）返回解析结果；secret `***`。
3. `GET /api/v1/.../config` 管理面 secret 默认掩码、`reveal=true` 解密且有 `config_reveal` 审计（沿用现有测试，加一条含模板字段的加密验证：模板结果不含 secret）。
4. `GET /v1/.../config?format=yaml|json|toml|env` 四格式包含解析结果；数据面 token 默认 reveal 行为不变。
5. 发布 409 detail.errors 包含 `group/key` 与错误码；Warn 模式（独立测试 app 或状态机策略）返回 warnings 200。
6. gRPC `GetConfig` 返回字符串解析结果且 secret 为 `***`、`masked=true`（rust 集成测试或 SDK 脚本）。

#### D. Shell e2e 脚本：`scripts/interpolation-demo.sh`（新增，CI 与 `dev-single-demo.sh` 并列）

骨架（与现有脚本同风格，`set -euo pipefail`；单机 `--dev-single`；端口用非冲突端口如 `8387`，BIN 默认 `server/target/debug/defing`）：

```bash
#!/usr/bin/env bash
set -euo pipefail
BIN=${BIN:-/home/alex/Projects/Defing/server/target/debug/defing}
PORT=${PORT:-8387}
BASE=${BASE:-http://127.0.0.1:$PORT}
cleanup(){ [ -n "${PID:-}" ] && kill $PID 2>/dev/null || true; }
trap cleanup EXIT

$BIN --dev-single --admin-password admin123 --allow-no-master-key --http-addr 127.0.0.1:$PORT >/tmp/dsh-interp.log 2>&1 &
PID=$!
for i in $(seq 1 20); do curl -sf $BASE/healthz >/dev/null && break; sleep 0.5; done
curl -sf $BASE/healthz >/dev/null
TOKEN=$(curl -sf -X POST $BASE/api/v1/login -H 'Content-Type: application/json' \
  -d '{"password":"admin123"}' | python3 -c "import json,sys;print(json.load(sys.stdin)['token'])")
AUTH="Authorization: Bearer $TOKEN"
DEV_TOKEN=$(sed -n 's/.*开发数据面 token = \([a-f0-9]*\).*/\1/p' /tmp/dsh-interp.log)
DP_AUTH="Authorization: Bearer $DEV_TOKEN"

# helper: 断言文件包含/不包含
need(){ grep -q -- "$2" "$1" || { echo "FAIL: $3 (missing $2)"; cat "$1"; exit 1; }; }
deny(){ ! grep -q -- "$2" "$1" || { echo "FAIL: $3 (unexpected $2)"; cat "$1"; exit 1; }; }
```

脚本场景（每节 echo 并断言）：

1. **建项目与结构**：项目 `svc-a`、`svc-b`、`svc-c`；结构含 `app` 组（`base_url` string、`port` int、`debug` bool、`flags` array、`meta` json、`path` string、`url` string=`http://{base_url}:{port}/{path}`、`secret_token` secret）与 `db` 组同名 `base_url`（测试歧义）。先发布不含歧义/悬空的最小结构成功；Block 场景用独立分支或项目避免污染主链路。
2. **基础本地引用 + 类型转换**：
   - 草稿：`base_url=api.local`、`port=8080`、`path=v1/items`、`debug=true`、`flags=["a","b"]`、`meta={"k": 1}`；`url=http://{base_url}:{port}/{path}?dbg={debug}&f={flags}&m={meta}`。
   - 发布前调用 preview：HTTP 200，`groups.app.url.str_value` 等于 `http://api.local:8080/v1/items?dbg=true&f=a,b&m={"k":1}`（JSON 紧凑化断言用 python json 解析后比较）。
   - 发布：断言 version 增加，`GET /api/v1/.../config`（管理面掩码）url 为期望值；`GET /v1/.../snapshot`（DP_AUTH）同样；`/v1/.../config` 四格式（yaml/json/toml/env）用 curl 分别断言包含解析后的 url（env 注意引号；用 python 断言）。
3. **转义与边界**：
   - 修改 `path` 或新增 string 项：`t1={{base_url}}` → 输出 `{base_url}`；`t2={{{base_url}}}` → 输出 `{api.local}`；`t3=literal-end}` → 原样；`t4=}}}}` → `}}`。
   - 断言 snapshot 中 exact 字符串（python 比较）。
4. **Block 错误矩阵**（每个用独立 request_id；断言 HTTP 409 且 config 版本不变）：
   - 空引用 `{}`；未闭合 `{base_url`；非法名 `{bad name}`；
   - 不存在 `{nope}`；未设值非必填 `{unset_field}`；
   - 歧义裸名（db/base_url 与 app/base_url 并存）→ detail 含 `ambiguous` 且版本不变；
   - 限定名 `{db/base_url}` 修复 → 发布成功并断言取 db 组值；
   - 自引用 / A↔B 环；
   - 引用 secret：`url={secret_token}` → 409 且 detail 不含 secret 明文（草稿 secret 值用唯一 marker `S3CRET_MARKER`，断言 `grep -v` 在响应、日志、snapshot 中都不出现）；
   - 展开超长：构造 raw 接近 64KiB 的引用目标 + 模板导致 >64KiB → 409。
   - 校验发布失败后草稿仍保留（`GET /api/v1/.../draft` 仍有该值，便于修复）。
5. **SSE watch 一致性**：启动 `curl -sN -H "$DP_AUTH" $BASE/v1/projects/svc-a/branches/dev/watch` 后台，发布修改 url 的值，断言事件 `changes` 中出现解析后的新 url（不是模板字符串）；沿用 dev-single-demo 的有界重试模式防 SSE 竞态。
6. **共享项模板 + Auto 级联**：
   - 共享库发布 string `shared_base` 值 `https://{base_url}/api`（v1）；
   - svc-a、svc-b 结构标记 `shared_url`（string，shared=true）并绑定 `shared_base`，各自 `base_url` 不同（a.local / b.local）；发布两分支，断言 a/b 的 shared_url 分别为 `https://a.local/api`、`https://b.local/api`；
   - 发布共享新值 `https://{base_url}/v2`（Auto 默认）：断言 svc-a、svc-b 各产生新版本（version 各 +1），`/snapshot` 的 shared_url 更新为 v2；未绑定的 svc-c 版本不变；
   - 断言事件类型（version history 含 `shared_cascade`）；
   - 共享发布失败原子性：让 svc-b 缺少 `base_url` 使重算失败，Block 模式下共享发布 409 且共享版本未推进、svc-a 也未升版；修复后发布成功；
   - Manual 模式：用 `--shared-cascade manual` 再起节点（或 state 单测覆盖），发布共享后分支版本不变，待分支发布后才更新。
7. **回滚一致性**：
   - 发布 v_a（base_url=old）→ 记录 url_old；修改 base_url=new 发布 v_b 记录 url_new；再改回；回滚 `POST .../rollback {to_version: v_a}` → 新版本 snapshot 的 url == url_old（即使当前共享值已是新值，回滚不重算）；随后 Shared Auto 级联 → 新版本按 v_a raw + 新共享值计算（断言确定性结果）。
8. **灰度一致性**：
   - 灰度发布：草稿修改 base_url=gray，url 引用；带灰度标签 snapshot 返回解析后的 gray url + gray=true；稳定客户端仍 old；
   - 灰度活跃时发布共享 Auto 更新：带灰度标签的 snapshot 中 shared_url 与 url 均更新（两个入口一致）；
   - 转正：`gray-promote` 后稳定快照为灰度解析结果，且之后共享 Auto 级联仍能重算（证明 raw 层随转正写入）；`gray-abort` 后清理。
9. **结构演进**：
   - 结构草稿删除被 url 引用的 `base_url` → 结构发布 Block 409（detail 指出 branch/ref）；改为新增引用目标跨组限定名等合法变更 → 成功；
   - 发布结构后新版本值不变（快照字符串仍是已解析结果，不变成模板）。
10. **全部输出入口一致性断言**（集中节）：
    - HTTP 管理 `/api/v1/.../config`、数据面 `/v1/.../snapshot`、`/v1/.../config` 四种 format、SSE watch changes、gRPC/SDK 均匹配同一期望值表；secret 在 snapshot/config 默认均 `***`（管理 reveal=true 时审计且只解密 secret 项，模板结果不含 secret）。
    - 键泄漏检查：脚本末尾用 `defing admin snapshot` 或 API `/api/v1/admin/snapshot` 导出（如可用）确认 raw 键存在且在版本裁剪后旧 raw 被删（或由 state 单测覆盖裁剪）。
11. **确定性/幂等**：同 request_id 重复发布断言版本/输出不变；重启进程后读取 snapshot 仍同值（数据落盘）；集群模式（可选）两节点一致断言（至少 state 单测字节级 dump 相等）。

CI 接入（`.github/workflows/ci.yml` e2e job 中，与现有脚本并列）：

```yaml
- name: interpolation demo
  run: ./scripts/interpolation-demo.sh
```

#### E. SDK 契约测试（不改协议，验证消费端）

- 在 `scripts/sdk-contract-test.sh` / `scripts/sdk-grpc-contract-test.sh` 增加断言：发布含 `{base_url}` 的 string 后，TS/Go/Python SDK 通过 HTTP snapshot 与 gRPC GetConfig 读到的该字段为解析后的字符串；secret 仍为 `***` 且 gRPC `masked` 语义不变。
- 运行命令：`./scripts/sdk-contract-test.sh`、`./scripts/sdk-grpc-contract-test.sh`。

#### F. Admin UI 测试

- 若有浏览器 e2e（现有 `scripts/ui-e2e-*.js` 风格）补充：草稿页输入 `{base_url}` → 点预览显示解析结果；发布悬空引用时错误面板显示 group/key/code；共享页提示模板；无 JS 控制台错误。
- 最低限度：API preview 测试 + 手工清单（`docs/09-admin.md` 或 PR 附截图）覆盖 UI 文案/错误展示。

#### G. CI 门禁

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-contracts.sh
./scripts/sdk-contract-test.sh
./scripts/sdk-grpc-contract-test.sh
./scripts/dev-single-demo.sh
./scripts/gray-demo.sh
./scripts/interpolation-demo.sh   # 新增
```

可通过标准：新增脚本退出码 0；全部输出入口断言通过；secret 明文唯一标记在上述所有响应/日志/snapshot 中均不出现；核心/状态/API 单测全绿。

## 10. 非目标（本方案明确不做）

- 不解析 int/float/bool/json/array/secret 字段自身的模板；
- 不支持跨项目字段引用（仅本分支内字段 + 绑定的共享项）；
- 不支持在字符串中拼接 secret 明文（显式拒绝）；
- 不做读取时动态重算/缓存（那是 proposal-2/3 的取舍）；「最新值」以最近物化版本为准；
- 不修改 proto/Value/SDK 协议形状；不新增 Command 变体（仅内部行为与存储键扩展）。

## 11. 摘要

方案名：**发布时物化派**。核心取舍：解析集中在发布/灰度发布/共享 Auto 级联的物化点，快照存最终值，读取全链路零解析、天然一致；通过稀疏 raw 模板层与共享级联整分支重算，解决回滚/灰度/共享更新的一致性，并以「禁止引用 secret + apply 不接触密钥」守住安全与 Raft 确定性。建议 e2e 脚本名：`scripts/interpolation-demo.sh`。主要风险：共享 Auto 级联在 Block 策略下的跨项目阻断、raw 层裁剪/迁移兼容、旧字符串花括号需转义、用户对「最新值需重新发布」的预期管理。