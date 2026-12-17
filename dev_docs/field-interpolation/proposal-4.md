# 方案 4：共享字段与最小侵入派（发布物化 + 共享级联重算 + 只加旁路元数据）

> 镜头：共享字段可引用性、绑定/级联与 UI；但覆盖 brief 的全部设计问题。
> 核心取舍：**所有输出入口零改动**（快照仍是已解析的普通值），解析只在状态机发布/级联/灰度物化时发生；历史快照旁边增加内部 `tpl/` 原始模板旁路用于级联重算与回滚；共享项既能通过现有「绑定」进入快照，也能用 `{shared:key}` 直接引用，并统一纳入级联/删除保护/UI 依赖展示。

---

## 0. 方案定位与与其它派的差异

| 维度 | 本方案做法 |
|---|---|
| 解析时机 | **发布时固化**（BranchPublish / GrayPublish / SharedPublish 的 Auto 级联重算）；读路径不解析 |
| 快照形状 | 不变（`group → key → Value`，值是解析后的普通值，secret 仍是密文） |
| 额外存储 | 仅新增内部 KV 旁路 `tpl/{p}/{b}/{v}`（该版本含模板时写），不改变 `VersionRecord`/proto/快照 wire |
| “最新值” | 已发布版本不可变；共享库更新在 **Auto 模式**立即级联重算引用分支并生成新快照版本；**Manual 模式**下次分支发布时重算；草稿预览永远看最新已发布共享值 |
| 共享可引用性 | 现有绑定项按普通项目字段被引用；另支持 `{shared:key}` 直接引用已发布共享项（无需先建结构项/绑定） |
| UI | 最小侵入：结构页只加提示；草稿页字符串字段加「引用助手 + 实时预览/诊断」；共享页依赖列表区分 binding/template 两种用法 |
| 输出入口 | `/v1/.../snapshot`、`/v1/.../config?format=yaml|json|toml|env`、gRPC、SSE watch、管理面 `/config`、Admin UI、SDK、CLI/env 导入导出 **全部天然一致**，因为它们都只消费快照/事件 |

**为什么不是读取时解析**：那需要改所有输出端（含 SDK、gRPC、watch 重放）并引入读放大/缓存失效；本方案让“输出具体配置的地方”永远拿到同一份不可变快照，风险最小。
**代价与补偿**：需要模板旁路才能做共享级联与回滚；方案用最小的内部 KV 旁路（仅含模板的版本才有）解决，不污染对外契约。

---

## 1. 语法与作用域（设计问题 1）

### 1.1 谁参与

- **模板宿主**：已发布结构（`Structure`）中 `type == string` 的普通项目 item 的**分支草稿值**（以及已物化进快照后该字符串值）。
- **不是模板宿主**：
  - `int/float/bool/json/array/secret` 类型字段（即使内容是含 `{}` 的文本）；
  - `shared=true` 的引用共享项：其值来自共享库，**按字面量**写入快照（共享库值本身不做插值，避免共享库成为跨项目模板注入面）；
  - 共享库中的 `string` 共享项值：仅作为**被引用源**，其内容按字面量输出，不递归解析；
  - 描述（description）、注释、结构定义等非值文本。
- 一个字符串字段可以同时是模板宿主与被引用源（多跳链）。

### 1.2 引用命名空间（无歧义、复用现有字符集约束）

现有 `valid_key_name` 允许 `[A-Za-z0-9._-]`，**禁止 `/`、`:`、`@`、`$`、空白**，且全局校验见 `validator.rs`。据此定义三种引用形式：

| 形式 | 解析目标 | 说明 |
|---|---|---|
| `{key}` | 本项目的 **item**（跨分组唯一时） | 需求示例 `http://{BASE_URL}:{PORT}/{PATH}`。若同名 key 存在于多个组 → 运行到发布校验时报 `ERR_REF_AMBIGUOUS`，必须写限定形式 |
| `{group/key}` | 本项目的 item（显式分组） | `/` 不会出现在合法 group/key 里，解析绝对无歧义 |
| `{shared:key}` | 集群共享库中**已发布**的共享项 | 直接引用，无需先建结构项/绑定；`shared:` 为保留前缀（大小写敏感，仅 `shared:` 小写识别）；key 必须存在且已发布（草稿不算） |

- **不支持的跨项目引用**：项目内字段只解析本项目，`{other-proj/key}` 只会被理解为「当前项目的 group=other-proj」→ 悬空报错。共享库是唯一跨项目通道（符合需求原意）。
- **共享绑定项**：项目结构里 `shared=true` 的 item 在快照里有自己的 `group/key`，其值是绑定共享项的已发布值（字面量）。因此它像普通字段一样能被 `{key}`/`{group/key}` 引用。绑定共享项**不再二次解析**其字符串内容。
- **大小写**：严格区分大小写；引用名与 key 精确匹配，不做 trim/大小写折叠；`{ PORT }`、`{Shared:PORT}` 不被识别为引用（按字面量处理，见 1.3）。

### 1.3 转义与字面量（向后兼容优先）

扫描规则（从左到右、单遍词法）：

1. `{{` → 输出字面量 `{`（消耗 2 字符）；`}}` → 输出字面量 `}`。
2. 遇到 `{`：向后找最近的 `}`；括号内容必须完整匹配 `valid_key_name` 或 `group/key`（两段均 `valid_key_name`）或 `shared:key`。匹配 → 引用节点；**不匹配 → `{` 作为普通字面量字符输出**（不吞字符，继续扫描后续字符）。
3. 找不到闭合 `}` → `{` 作为字面量。
4. 其他字符原样输出。

这样既有合法值里的 JSON 片段（如 `{"a":1}` 含引号，不匹配 grammar）、CSS、模板文本都不会因升级报错；只有“看起来完全像合法引用”的 token 才参与解析。副作用：拼写错误（如 `{PORT }`）会静默保留字面量——UI 引用助手与预览会降低此风险（见 §7）。

### 1.4 边界格式规则表

| 输入 | 输出/行为 |
|---|---|
| `{PORT}`（唯一 key） | 展开为 PORT 值 |
| `{redis/port}` | 展开 redis 组 port |
| `{shared:BASE_URL}` | 展开共享库已发布 BASE_URL |
| `{{PORT}}` | 字面量 `{PORT}`（不展开） |
| `{{}}` | 字面量 `{}` |
| `{PORT`（未闭合） | 字面量 `{PORT` |
| `{}` / `{ PORT }` / `{a b}` / `{"a":1}` | 字面量（非引用 grammar） |
| `{a/b/c}` | 字面量（两个以上 `/` 不匹配） |
| `{shared:}` / `{shared:a/b}` | 字面量（非法 key） |
| `{shared:KEY}` 但仅存在共享草稿未发布 | 发布期错误 `ERR_REF_SHARED_UNPUBLISHED` |
| `{key}` 同名多组 | 发布期错误 `ERR_REF_AMBIGUOUS`（提示写 `{group/key}`） |
| `{missing}` / `{shared:missing}` | 发布期错误 `ERR_REF_DANGLING` |
| `{A}` 的值是 `{B}`，B 的值是 `x` | 多跳展开为 `x` |
| `{A}`→`{A}` 或 A→B→A | 发布期错误 `ERR_REF_CYCLE`（带链路） |
| 引用 secret 项/secret 共享项（`type=secret` 或 `secret=true`） | 发布期错误 `ERR_REF_SECRET`（永不输出明文） |
| 渲染时引用结果恰含 `{` | 不再二次扫描（解析是图求值，不是字符串反复替换；`{{...}}` 只在源模板扫描时处理） |

---

## 2. 解析时机与“最新值”语义（设计问题 2）

### 2.1 时机总表

| 场景 | 时机 | 内容来源 | 是否改版本 |
|---|---|---|---|
| 分支草稿保存 `PUT .../draft` | 不解析（只做既有值类型校验） | — | 否；可返回软诊断（见 §4.4） |
| 草稿预览 `GET .../draft/preview`（新增） | 请求时纯函数计算 | 当前草稿 + 绑定 + **最新已发布**共享库；secret 掩码 | 否 |
| 正式发布 `BranchPublish` | 状态机 apply 内 `materialize_resolved` | 草稿 + 绑定 + 当前已发布共享库；按 `PublishPolicy` | 写新版本快照（已解析）+ `tpl/` 旁路 |
| 灰度发布 `GrayPublish` | 同上（共用 `materialize_resolved`） | 同上 | 写灰度快照（已解析）+ `tpl-gray/` 旁路；稳定版不变 |
| 共享发布 `SharedPublish` Auto | apply 内级联 | 依赖分支**活动版本**的 `tpl/` + 最新共享库；绝不混入分支未发布草稿 | 每个依赖分支生成一个新 `SharedCascade` 版本（整分支一次重算，去重） |
| 共享发布 `SharedPublish` Manual | 不级联 | — | 仅共享库版本推进；依赖分支下次发布时用最新共享值 |
| 回滚 `Rollback` | 不重新解析 | 复制目标版本快照 + 目标版本 `tpl/` 旁路 | 新版本内容与目标版本一致（历史保真） |
| 结构发布 `StructurePublish` | 值不变 | 复制原快照；`tpl/` 旁路过滤到新结构中仍存在的项；执行一次当前活动版本重解析校验（按 policy） | 结构版本推进，值快照不变 |
| 灰度转正 `GrayPromote` | 不重新解析 | 灰度快照原样转正；`tpl-gray/` 复制为 `tpl/` | 新版本=灰度内容 |
| 历史版本查询 `version != 0` | 永不重算 | 该版本快照原样 | 否 |
| 读取输出（snapshot/config/gRPC/watch/Admin/SDK） | 永不解析 | 快照原样（+既有 secret 掩码/解密策略） | 否 |

### 2.2 “最新值”的精确含义

- **快照 = 某次发布事件时刻的确定性结果**；版本不可变，历史不随共享库变化（回滚/灰度/对比/审计可复现）。
- **Auto 模式是默认**：共享项发布 vN 后，所有绑定它**或**直接 `{shared:key}` 引用它（以及经多跳间接依赖它）的分支，若其活动版本模板旁路引用了该值，会立即得到 `SharedCascade` 新版本；客户端 watch 收到事件后拉取/重放得到最新装配结果。
- **Manual 模式**：共享发布不动分支版本（防风暴开关语义不变）；引用分支在下一次 BranchPublish 时用最新共享值解析。
- **草稿隔离**（既有 I4 不破坏）：共享级联重算依赖分支的**已发布模板旁路**，不读取 `value_draft`；分支草稿未发布变更不会因共享级联泄漏进快照。
- **草稿/预览**：看到的是“如果现在发布”的结果（含最新共享库与当前绑定），但不写任何状态。
- **跨项目**：仅共享库通道（`{shared:key}`）；项目 A 的字段不能被项目 B 引用（无语法）。

### 2.3 全部输出入口一致性保证（最小侵入的关键）

因为所有输出端都只读快照/事件，新增逻辑不触及它们：

| 入口 | 一致性的来源 |
|---|---|
| `GET /v1/projects/{p}/branches/{b}/snapshot`（数据面，含灰度身份解析） | 读已解析快照；secret 恒掩码（既有 `apply_secret_policy`） |
| `GET /v1/.../config?format=yaml/json/toml/env` | 同上；四种格式只是把已解析字符串值序列化 |
| gRPC `GetConfig` / watch | 快照与事件 diff（事件由解析后快照计算，`compute_diff` 天然一致） |
| SSE `/v1/.../watch` | 重放走 `snapshot_of`，新事件来自发布时解析后的 diff |
| 管理面 `/api/v1/.../config`（默认掩码，`reveal=true` 审计解密） | 读快照；只在输出前做既有 secret 策略 |
| Admin UI（草稿页 active 值、配置页、分支对比） | 读这些端点；新增草稿预览调用新端点 |
| SDK（TS/Go/Python HTTP/gRPC） | 协议不变，拿到的字符串已经是装配结果 |
| CLI / env 导入导出 | env 导入的字符串成为草稿字面量，发布时按同一规则解析；导出读快照 |
| 备份/恢复（`dump_all`/`restore_all`）、Raft 日志/快照 | 快照 key + 旁路 key 都在 KV 里随状态机复制/备份；恢复后一致 |
| 灰度状态/对比/diff | 均基于既有快照；无新增解析路径 |

**新增的可见输出只有草稿预览**，它复用同一解析核心，不属于“配置产物”。

---

## 3. 引用目标值类型转换与 secret 安全（设计问题 3）

### 3.1 类型转换表（目标 → 字符串）

| 目标类型 | 转换规则 | 示例 |
|---|---|---|
| String（项目普通字段） | 递归解析其模板后的结果 | `"8080"` |
| String（共享库/共享绑定项） | 字面量原样（不递归解析） | `"https://api.example.com"` |
| Int | `i64` 十进制，无分隔符，负号 `-` | `6379` → `"6379"` |
| Float | 规范化 JSON 数字文本（`serde_json` 紧凑输出；非有限数报 `ERR_REF_FLOAT_NONFINITE`） | `1.5` → `"1.5"`，`1.0` → `"1.0"` |
| Bool | `"true"` / `"false"`（小写） | `true` → `"true"` |
| Json | 解析后规范化紧凑 JSON（对象 key 递归排序，消除输入格式差异） | `{"a": 1}` → `"{\"a\":1}"` |
| Array | 元素按顺序用 `,` 连接（无空格，与 env 渲染一致；元素为字符串字面量） | `["x","y"]` → `"x,y"` |
| Secret（`type=secret` 或 `secret=true`，含共享 secret） | **禁止引用**：发布期 `ERR_REF_SECRET` | — |

说明：转换发生在**状态机 apply 内、不解密**。Float/Json 规范化只依赖值本身，保证跨节点/重放字节一致。Json 规范化需自行递归排序（即使关闭/开启 `preserve_order` 特性也确定）。

### 3.2 Secret 安全策略（硬规则）

1. **secret 永不能作为引用目标**：`ty == Secret` 的项目项、任何 `secret == true` 的项（含共享项）被 `{...}` 引用即报 `ERR_REF_SECRET`（Block 模式拦发布；Warn 模式保留原模板字面量，绝不解密）。
2. **不做“把 secret 拼进字符串”**：因为字符串快照会以明文/可掩码形式流出（HTTP snapshot、YAML、gRPC 都会把 String 当非 secret 输出），一旦拼入就无法按字段掩码，等价于明文泄漏。故在源头禁止，而不是事后掩码。
3. 状态机不持有主密钥，apply 里无法（也不应）解密；解析核心的输入只有密文占位与类型信息，从架构上杜绝 apply 非确定性/密钥依赖。
4. 引用 **非 secret 字段** 的结果若因用户输入里本身含有敏感字面量，不属于本功能安全边界（与现有字符串字段同权）。
5. 预览接口/错误信息/审计/日志：诊断只包含路径与 token 文本（如 `{shared:key}`），**不包含被引用值内容**；预览响应一律走既有掩码策略（secret 字段显示 `***`，不提供 reveal）；`config_reveal` 审计行为不变，新功能不新增解密入口。
6. gRPC/`/snapshot` 的 `***` 掩码逻辑（`wire::masked_value`、`apply_secret_policy`）完全不变；由于解析结果中不存在“由 secret 派生出的明文字符串”，掩码不会漏。
7. 未来若需要 secret 别名，仅允许“整值拷贝到 secret 类型字段”这种保持密文/掩码语义的专门语法（本方案不做，写进后续扩展）。

---

## 4. 图算法、校验位置与健壮性（设计问题 4）

### 4.1 模型与算法（纯函数，新建 `dsh-core/src/interpolate.rs`）

输入：
```rust
pub struct ResolveCtx<'a> {
    /// 待解析快照（草稿值 + 绑定共享值；已是 group→key→Value）
    pub raw: &'a SnapshotMap,
    /// 结构定义（item 类型、shared 标记；用于确定谁可作宿主、谁按字面量）
    pub structure: &'a Structure,
    /// 共享库查找：只返回**已发布**共享项；另需能区分“只在草稿中存在”
    pub shared: &'a dyn Fn(&str) -> SharedLookup, // Published(SharedItem) | DraftOnly | Missing
}
pub struct ResolveOut {
    pub resolved: SnapshotMap,            // 解析后快照（secret/非字符串原样）
    pub diagnostics: Vec<RefDiagnostic>,  // 确定性排序
    pub shared_deps: BTreeSet<String>,    // 本次解析触达的直接共享 key（供旁路/调试）
    pub has_template: bool,               // 是否有任何宿主含引用（决定是否写 tpl 旁路）
}
pub struct RefDiagnostic {
    pub code: RefCode,      // 见 4.2 表
    pub group: String, pub key: String,
    pub token: String,      // 如 "{shared:BASE}"，不含值
    pub offset: usize,      // 在源模板中的字节偏移
    pub chain: Vec<String>, // 环/悬空链路（节点名 "g/k" 或 "shared:key"）
    pub message: String,
}
```

算法：
1. 建立本项目的 key 索引（`key → Vec<group>`，多组即歧义）与 item 类型表。
2. 对每个宿主（结构顺序或 `BTreeMap` 顺序一致；统一用 `BTreeMap` group/key 顺序以获得确定性）执行 **DFS + 记忆化**：
   - 节点 = 项目字段 `(group,key)` 或共享 `shared:key`；
   - 状态色：White/Gray/Black；Gray 再次访问 → `ERR_REF_CYCLE`（chain 为当前栈）；
   - 共享节点是叶子：只做类型/值取出→字符串化，不解析其内容；
   - 项目 String 节点：沿字符串扫描出引用列表，逐个求值并拼接；非 String 项目节点作为目标时直接按转换表取值（不解析）；
   - 解析结果记忆化，保证多跳只算一次。
3. 边界限制：
   - 最大解析深度 `MAX_REF_DEPTH = 16` → `ERR_REF_DEPTH`；
   - 单字段最多引用数 `MAX_REFS_PER_VALUE = 128` → `ERR_REF_TOO_MANY`；
   - 单字段解析后字符串长度 ≤ `MAX_VALUE_BYTES = 64 KiB`（复用现有常量；注意按字节计）→ `ERR_REF_TOO_LONG`；
   - 整份快照解析后所有字符串总字节数 ≤ `MAX_RESOLVED_TOTAL_BYTES = 64 MiB`（防组合爆炸/放大）→ `ERR_REF_TOTAL_LIMIT`；
   - 扫描时记录每个引用的字节偏移用于诊断排序。
4. 错误收集**不中断**（尽量一次列出全部问题，便于 UI 展示）；每字段若任意诊断，则该字段的解析结果定义为原始模板字面量（仅 Warn 模式会写入快照；Block 模式整体拒绝）。
5. 确定性：`BTreeMap` 遍历；诊断按 `(group, key, offset, code, token)` 排序；不读取时钟/请求/随机/密钥。

### 4.2 诊断码表

| code | 触发 | Block 模式 | Warn 模式 |
|---|---|---|---|
| `ERR_REF_DANGLING` | 项目内找不到 item（含跨项目写法） | 拒绝发布 | 告警 + 该字段保留原模板字面量 |
| `ERR_REF_SHARED_UNPUBLISHED` | `{shared:k}` 只有共享草稿/从未发布 | 拒绝 | 同上 |
| `ERR_REF_AMBIGUOUS` | `{k}` 在多个组同名 | 拒绝 | 同上 |
| `ERR_REF_CYCLE` | 自引用/任意环（含经共享绑定字段的多跳） | 拒绝 | 同上 |
| `ERR_REF_DEPTH` / `ERR_REF_TOO_MANY` / `ERR_REF_TOO_LONG` / `ERR_REF_TOTAL_LIMIT` | 超限 | 拒绝 | 同上 |
| `ERR_REF_SECRET` | 目标是 secret 类型/secret 标记 | 拒绝 | 同上（永不输出值） |
| `ERR_REF_FLOAT_NONFINITE` | float 为 NaN/Inf | 拒绝 | 同上 |
| `ERR_REF_TYPE_HOST` | 理论上非 String 宿主不会被扫描；防御性 | 拒绝 | 同上 |

### 4.3 发布拦截策略与校验位置

沿用现有 `PublishPolicy`（命令里编码，apply 确定性）：

| 阶段 | 校验内容 | 失败行为 |
|---|---|---|
| 草稿保存 `PUT draft` | 仅既有类型校验（不变）。可选：对含引用字符串跑纯诊断，作为**非阻塞 warnings** 返回在响应（不改变 HTTP 成功码，不影响草稿状态） | 只有既有类型错误才 422/400 |
| 结构保存/结构发布 | 既有结构校验；结构发布时额外用新结构对每个分支活动版本的 `tpl/` 跑一次诊断（删除被引用字段/翻转 shared 等） | Block：拒绝结构发布 `ERR_PUBLISH_BLOCKED`（detail.errors）；Warn：继续并记录 warnings |
| 发布 / 灰度发布 | `materialize_resolved` 中：既有完整性校验 + 解析诊断 → 合并 `errs` | Block：`ERR_PUBLISH_BLOCKED`（detail.errors，含 code/token/chain）；Warn：写版本并附 warnings，出错字段保留模板字面量 |
| 共享发布 Auto | 先收集依赖分支（binding ∪ 模板直接引用），逐个用新共享库重算；任一分支 Block 诊断 → 整个 SharedPublish 拒绝（原子，不落共享新版本） | Block：拒绝；Warn：该分支出错字段保留原字面量/旧解析值并继续（记录到响应 warnings） |
| 共享发布 Manual | 不做依赖重算校验 | 错误在下一次分支发布暴露 |
| 删除共享项 | 依赖 = 现有 `shared_bindings` ∪ 全部项目活动版本 `tpl/` 中 `{shared:key}`（含多跳引用记录：扫描 tpl 文本即可识别直接 token；绑定项字符串共享值按字面量不产生多跳，因此直接 token 扫描足够） | 有任一依赖 → 409 Conflict（带来源列表，含 kind） |
| 读取路径 | 不校验、不解析（快照已解析）；旧快照永不失败 | — |

> 共享发布校验需要“预演解析”：实现上先在内存对整个依赖集合做只读重算收集诊断，全部通过后再按 `save_pending` 写共享项与级联版本；失败直接返回错误（沿用状态机 apply 暂存语义，未提交 pending 不生效）。

### 4.4 草稿预览接口（新增，只读）

`GET /api/v1/projects/{p}/branches/{b}/draft/preview`（管理面会话/项目管理员本人项目；线性读门控同其他读）：

响应形状：
```json
{
  "project": "order-service", "branch": "dev",
  "resolved_preview": { "app": { "url": { "type": "string", "str_value": "http://10.0.0.9:8080/health" } } },
  "diagnostics": [
    { "code": "ERR_REF_CYCLE", "group": "app", "key": "url", "token": "{b}",
      "offset": 7, "chain": ["app/url", "app/b"], "message": "循环引用: app/url -> app/b -> app/url" }
  ],
  "has_templates": true
}
```
- 输入 = 当前分支草稿（对未在草稿里的 secret 沿用活动快照密文，与发布一致）+ 当前绑定 + 绑定共享值 + 最新已发布共享库；不写状态。
- secret 输出一律 `***`（复用 `masked_value`），不提供 reveal；诊断不含值。
- 无草稿也返回（按空草稿计算完整性/绑定诊断，便于 UI 实时提示）。

---

## 5. 共享项可引用性、绑定/级联与 UI（本方案镜头重点）

### 5.1 共享字段可引用性的双层模型

1. **绑定模型（现状，主路径）**：结构 `shared=true` 的 item + 分支 `shared_bindings[group][key] = shared_key`。发布时把共享项已发布值写入快照对应 `group/key`。该值可被其他字符串字段引用为 `{key}` / `{group/key}`（按字面量字符串化；非 String 绑定项按 §3.1 转换）。
2. **直接引用模型（新增，轻量）**：任意 String 字段可写 `{shared:key}` 直接拿共享库已发布值，无需在结构里建 shared item、无需绑定。适用 `http://{shared:HOST}:{shared:PORT}/{PATH}` 这类“跨项目公共常量”场景。不创建结构项意味着不能按分支绑定不同共享项——那正是绑定模型存在的理由；两种模型共存，UI 会引导“要按分支切换共享值用绑定；只是引用常量用 `{shared:key}`”。

共享项类型约束（引用时）：
- 可作为直接引用的共享项：`string/int/float/bool/json/array`，`secret` 或 `secret=true` → `ERR_REF_SECRET`；
- 共享项 `string` 值按字面量输出（不解析内部 `{}`）；
- 共享项的类型变更：现有共享编辑流程对被引用项改类型有确认弹窗；新增：若改动导致某直接引用变 secret，则在共享发布 Auto 预检时报 `ERR_REF_SECRET` 拒绝；变其他非 secret 类型时按新类型转换（多数仍可字符串化），UI 确认弹窗文案补充“模板引用将按新类型转换/若为 secret 将被拒绝”。

### 5.2 依赖发现与级联算法

```
依赖(shared_key) = { (p,b) | ∃ binding(p,b) 指向 shared_key }
                 ∪ { (p,b) | p,b 活动版本的 tpl 旁路中任一模板含 {shared:shared_key}
                         或通过绑定项/多跳间接触达 shared_key }
```
实现：
- 直接 token：扫描各项目各分支活动版本的 `tpl/` 旁路（只扫描含模板的版本；旧版本无旁路 → 无直接引用）。旁路里保存模板原文，正则/词法扫描 `{shared:key}` 即可。
- 间接触达：若模板引用了一个绑定项 `g/k`，其绑定共享 key 为 S，则改 S 时该分支也要重算；等价于“绑定依赖 ∪ 直接 token 依赖”已覆盖（因为绑定依赖按 branch 维度收集：只要该分支任一绑定指向 S，就整分支重算一次，自然覆盖经该绑定字段的多跳）。
- 去重：按 (p,b) 收集 BTreeSet，**每分支每次 SharedPublish 至多生成一个 SharedCascade 版本**（即使多个绑定/多处引用指向同一 key；若同批共享发布多个 key，按发布顺序合并计算最终快照后一次级联，或逐 key 但同分支去重——选择：按 draft key 排序，对 (p,b) 收集成一次最终重算，减少版本风暴；事件仍每个受影响分支一个）。这与现状“每个 (group,key) 一次版本”不同，更少噪音，测试需覆盖。
- 重算输入：分支活动版本的 `tpl/` 旁路（若缺失 → 兼容降级：仅对 binding 指向的 item 执行旧逻辑单键替换，不做模板解析）；当前结构；当前 `shared_bindings`；**最新已发布共享库**（本批共享发布应用后的状态）。
- 输出：新快照 = 解析结果；diff 与 active 快照比较；写新版本（`event_ty=SharedCascade`，operator=`"shared"`）；写新 `tpl/` 旁路（原始模板 + 当前绑定值）。
- Manual 模式跳过级联（保持现有）。

### 5.3 回滚、灰度、结构演进与共享旁路的一致性

| 事件 | 快照 | `tpl/` 旁路 |
|---|---|---|
| BranchPublish | 解析后快照 | 写该版本原始模板快照（草稿值 + 绑定值，解析前）；无任何模板引用则删除旧旁路（新版本无 `tpl` key） |
| GrayPublish | 灰度快照=解析后 | 写 `tpl-gray/{p}/{b}/{seq}` |
| GrayPromote | 新版本快照=灰度快照 | 复制 `tpl-gray` → `tpl/{vno}` |
| GrayAbort | 丢弃灰度快照（既有逻辑） | 删除 `tpl-gray` |
| Rollback(to v) | 新版本=目标版本快照 | 复制目标版本 `tpl/`（无则删除新版本旁路）；**不按最新共享重算** |
| StructurePublish | 值不变 | 复制活动版本 `tpl/` 并按新结构过滤：删除已不存在 item、翻转非 String/shared 项；按新结构跑解析校验 |
| SharedCascade | 重算后的新快照 | 新原始模板快照（模板不变，绑定值/共享值体现在解析时） |
| 版本裁剪 `prune_versions` | 既有 | 同步删除对应 `tpl/` 与 `tpl-gray` key（避免泄漏/占空间） |

注意：原始模板旁路中的 secret 字段仍是密文（草稿里就是密文），不含明文；旁路永不对外暴露。

### 5.4 Admin UI 交互（最小侵入 + 引用助手）

**结构页（`server/crates/dsh-api/admin/app.js` 结构编辑器）**
- 不改结构模型。仅对 `type=string` 行加一行灰色提示：「字符串值支持 `{key}` 引用本项目字段、`{shared:key}` 引用共享库；字面量花括号写 `{{ }}`（如 `{{PORT}}`）」。
- 勾选「引用共享」时提示：引用项值来自共享库，不可被当作模板解析（其值可被其他字段引用）。

**草稿页（重点）**
- 字符串输入（现为 `<input>` 或 `<textarea data-text-key>`；统一建议含模板的字符串用 textarea，或保留现有控件）旁加两个小按钮/徽章：
  1. **引用助手（下拉/弹层）**：列出当前项目可引用字段（`key` 唯一时显示 `{key}`，多组同名显示 `{group/key}`，附类型标注）与共享库已发布项（`{shared:key}`，secret 项置灰不可选）；点击插入到光标处；数据来自现有 `GET /structure`、`GET /shared`（已有）。
  2. **预览/诊断**：输入防抖 ~400ms 调 `GET /draft/preview`（仅当字段含 `{` 时触发；整分支一次请求缓存结果），在字段下方显示解析后的值（等宽、只读；secret 目标不出现）或诊断列表（code + 路径 + token + chain）。发布前无需保存也可看到问题。
- 字符串字段若已保存值含引用，行上显示「模板」小徽章（由预览端点/列表数据判断含 `{`）；保存草稿响应里携带的 warnings 以 toast/inline 提示（不阻止保存）。
- 发布按钮：发布返回 `ERR_PUBLISH_BLOCKED` 时，把 `detail.errors` 中的引用诊断以表格/列表弹窗展示（路径、token、原因、修复建议如“改用 `{group/key}`”/“删除循环”），并高亮对应字段行。
- 发布前草稿页仍展示既有 dirty 提示；不改保存/乐观锁流程（`shared_bindings` 收集逻辑不变）。

**共享库页**
- 列表「N 处」的 `refs` 数据新增字段：`kind: "binding" | "template"`（模板引用时 `group/item_key` 为宿主字段路径，`project/branch` 定位分支）；悬浮/行内展示同时列出两类并标注（绑定 / 模板引用）。
- 删除按钮：若存在任一 template 引用，也走既有删除确认/拒绝流程（服务端 409 文案含来源列表）。
- 编辑弹窗：`she-edit-hint` 文案区分「N 处绑定 + M 处模板引用，发布后自动级联」；类型变更确认框文案补充：改为 secret 时模板引用将被拒绝（发布被拦）。
- 共享项值输入为 string 类型时，提示「共享值按字面量使用，不解析 `{...}`」（避免用户误以为共享值里可写模板）。

**配置/对比/版本页**：不改（展示的是已解析快照，天然正确）；可在配置页值旁对已解析字符串不加额外标记（保持最小侵入）。

---

## 6. 演进、兼容、性能与 Raft 确定性（设计问题 5）

### 6.1 旧数据与旧版本兼容

- **旧快照/旧版本**：没有 `tpl/` 旁路 → 一律视为字面量快照，**永不回溯解析**（升级前发布的 `{PORT}` 保持原样历史不变）。只有升级后新发布的版本才启用插值，用户通过“重新发布”显式 opt-in。
- **存量草稿里的 `{...}`**：若碰巧匹配合法 key 且该 key 存在，下次发布会展开；若不存在，Block 模式下会被 `ERR_REF_DANGLING` 拦截（Warn 模式继续且保留字面量）。升级说明与迁移建议：对确实要字面量的写 `{{...}}`；提供发布前草稿预览让用户先看到差异。风险评估见 §8。
- **旧分支级联**：无旁路的老分支在共享发布时走旧单键替换逻辑（保持字节兼容）；一旦该分支做过一次新发布（写入旁路）就启用新重算路径。
- **旧数据反序列化**：`BranchState`/`VersionRecord`/`SharedItem`/`ItemDef` **零新增必填字段**（无 schema 破坏）；旁路是独立 KV key，旧节点读不到也不影响（但注意：旧节点不写旁路，滚动升级期间新节点对旧节点写的版本无旁路 → 降级为字面量/旧级联逻辑，安全；新功能需全集群升级后生效，写入兼容说明）。
- **proto/OpenAPI/schema**：
  - `proto/config.v1.proto`：**不变**（快照/事件形状不变）。
  - `schema/storage.v1.schema.json`：持久化实体形状不变（旁路是内部 KV，不属对外实体；可加注释说明 `tpl/` key 布局）。
  - `api/openapi.v1.yaml`：仅**增量**——新增 `GET /api/v1/projects/{p}/branches/{b}/draft/preview` 的 path 与 schema；`SharedItem.refs[]` 增加可选 `kind` 字段；发布响应已有 `warnings`（沿用）；draft 保存响应可新增可选 `warnings`。旧客户端忽略新字段（OpenAPI 无破坏性变更）。
  - `scripts/check-contracts.sh` 原样通过（也许需在 schema 的 AuditEntry action 不新增动作；如新增审计动作需同步枚举——本方案**不新增审计 action**，共享级联仍由既有 SharedCascade/事件覆盖，不需要 reveal 新审计）。
- **升级/降级矩阵**：写进 docs；集群全量升级后启用插值；混跑期旧节点不识别 `tpl/` 只是不写旁路，不会损坏数据，但可能把该版本当字面量（新节点随后升级后可正常工作，已有旁路保留）。

### 6.2 性能与存储

- 解析复杂度：单次发布 O(字段数 + 引用数 + 共享查找)，记忆化后每条链一次；相对发布已有 JSON 序列化/加密开销可忽略。复用 `get_shared` 的 KV 读（可加本次解析内缓存）。
- 存储：`tpl/` 旁路只在含模板的版本写入，大小 ≈ 该版本原始快照（草稿值），最多约快照 2 倍；无模板项目零开销。版本裁剪同步清理。
- 共享发布依赖扫描：延续现有 `shared_usage` 的 O(项目×分支) 扫描，增加读取含模板分支的旁路（仅活动版本一个 key）；若项目多可后续加反向索引（不在本期，记风险）。
- 读取放大：**零**（读路径完全不变）。
- 共享发布同分支多依赖去重，比现状减少版本数。

### 6.3 Raft/状态机确定性

- apply 内只读复制状态：`structure`、`value_draft`、`shared_bindings`、已发布快照、`tpl/` 旁路、`get_shared` 已发布共享项（**不读 shared_draft**）。
- **不读**墙钟、请求客户端、随机数、主密钥/解密（secret 禁用引用）；`now_ms` 仍只作数据字段。
- 所有迭代 `BTreeMap/BTreeSet` 排序；错误列表排序；Float/Json 规范化确定；共享发布批内先校验后写入，失败不产生 pending 副作用（沿用 `save_pending` 语义）。
- 共享级联对 (p,b) 去重后固定顺序（BTreeSet）写版本；事件顺序确定，watch 重放一致。
- 幂等：重复 request_id 发布仍由既有逻辑短路；SharedPublish 同理。

---

## 7. 文件级改动清单与接口/数据形状

### 7.1 文件清单

| 文件 | 改动 |
|---|---|
| `server/crates/dsh-core/src/interpolate.rs`（新增） | 词法扫描、引用 grammar、图解析（DFS/记忆化/环/深度/限额）、类型转换（含 JSON 规范化）、诊断与排序、单测（覆盖 §1.4 边界表 + 图/限额/secret） |
| `server/crates/dsh-core/src/lib.rs` | 导出 `interpolate` 模块与类型 |
| `server/crates/dsh-core/src/limits.rs` | 新增 `MAX_REF_DEPTH=16`、`MAX_REFS_PER_VALUE=128`、`MAX_RESOLVED_TOTAL_BYTES=64MiB` |
| `server/crates/dsh-core/src/keys.rs` | 新增 `tpl_key(p,b,v)` → `tpl/{p}/{b}/{v}`、`tpl_gray_key(p,b,seq)` → `tpl-gray/{p}/{b}/{seq}`（沿用既有 key 前缀布局与转义约定） |
| `server/crates/dsh-core/src/state.rs` | `materialize_resolved` 集成解析（返回 warnings、raw 模板旁路）；`apply_publish`/`apply_gray_publish` 写旁路；`cascade_to_branch` 升级为分支级重算（兼容无旁路旧逻辑）；`apply_shared_publish` 依赖收集（binding ∪ tpl 直接 token）、预检、去重、去 Manual 差异；`apply_rollback`/`apply_publish_structure`/`apply_gray_promote`/`apply_gray_abort` 旁路复制/过滤/删除；`apply_shared_delete` 依赖含模板引用；`shared_usage` 扩展返回 kind + 模板引用扫描；`prune_versions` 清理旁路；新增只读 `preview_branch(...)`；`get_shared_lookup(key)` 区分 Published/DraftOnly/Missing |
| `server/crates/dsh-core/src/validator.rs` | 可选：抽出模板扫描辅助（或只在 interpolate 中），不改既有校验语义 |
| `server/crates/dsh-core/src/command.rs` | **无改动**（无新命令；Policy/CascadeMode 已有） |
| `server/crates/dsh-publish/src/lib.rs` | 复用现有 `PublishOutcome.warnings`；新增 preview 调用封装（只读，不经 Raft） |
| `server/crates/dsh-api/src/lib.rs` | 新增 `GET /api/v1/projects/{p}/branches/{b}/draft/preview` handler（鉴权：管理会话/项目管理员本人项目；线性读门控；掩码策略）；`update_draft` 响应附可选 warnings；`project_detail` 的 `shared_refs` 不改形状（解析值已由快照/共享读取）；`list_shared` refs 增 `kind`；发布错误 `detail.errors` 直接透传诊断对象（既有结构兼容：errors 为字符串或对象？——统一为既有 errors 字符串 + 新增结构化 `detail.diagnostics` 以免破坏旧前缀匹配；UI 优先读 diagnostics）；路由注册 |
| `server/crates/dsh-api/src/grpc.rs` | **无改动** |
| `server/crates/dsh-api/admin/app.js`, `index.html`, `styles.css` | §5.4 UI：结构提示、草稿字符串引用助手/预览/诊断/发布错误高亮、共享页 refs kind 展示与文案、共享 string 值字面量提示 |
| `api/openapi.v1.yaml` | 增量：preview path/schema；`SharedItem.refs[].kind`；draft 更新响应 warnings；发布错误 diagnostics（可选） |
| `proto/config.v1.proto` | 无改动 |
| `schema/storage.v1.schema.json` | 无必选实体改动（可补内部 KV 说明注释） |
| `docs/` | 更新 `03-structure.md`/`06-shared.md`/`08-curl.md` 或新增 `docs/10-field-interpolation.md`：语法、转义、类型转换、secret 禁止、Auto/Manual/回滚/灰度语义、升级迁移、预览接口 |
| `scripts/field-interp-e2e.sh`（新增） | §8 的 shell e2e |
| `scripts/ui-e2e-field-interp.js`（新增） | §8 的 CDP UI e2e |
| `scripts/sdk-field-interp-test.sh`（新增，或扩展 sdk-contract-test） | TS/Go/Python + gRPC 验证装配结果一致 |
| CI 配置（如 `.github/workflows/` 或仓库 CI 脚本） | 加入上述脚本门禁 |

### 7.2 关键接口/数据形状

**内部旁路 KV（不对外）**
```
tpl/{project}/{branch}/{version}   -> SnapshotMap JSON（原始模板：草稿值 + 绑定值，secret 仍密文）
tpl-gray/{project}/{branch}/{gray_seq} -> SnapshotMap JSON
```

**发布错误（Block）**
```json
{
  "code": "ERR_PUBLISH_BLOCKED",
  "message": "publish blocked: 3 validation error(s)",
  "detail": {
    "errors": ["app/url: {PORT}: dangling reference ..."],
    "diagnostics": [
      { "code": "ERR_REF_DANGLING", "group": "app", "key": "url", "token": "{PORT}",
        "offset": 7, "chain": ["app/url"], "message": "..." }
    ]
  }
}
```
（保留既有 `errors: string[]` 兼容 SDK/CLI/旧 UI；新增 `diagnostics` 供新 UI。）

**共享列表 refs**
```json
{ "project": "order-service", "branch": "dev", "group": "app", "item_key": "url", "kind": "template" }
```
`kind` 缺省（旧节点）视为 `binding`。

**API 一致性检查点（不新增输出接口）**：snapshot/gRPC/config 四格式/watch 管理面均只读既有快照；diff/版本对比/rollback/gray 均用快照。

---

## 8. 完整 e2e 测试预案（设计问题 6）

测试分层 + 具体命令 + 断言。所有脚本独立端口/临时 data-dir，互不干扰；`set -euo pipefail`；用 python3 做 JSON 精确断言（避免 grep 宽松匹配）。

### 8.1 层 1：core 单测（`cargo test -p dsh-core`）

新增 `interpolate.rs` 内 `#[cfg(test)]` 覆盖：
- 语法边界表逐条：`{PORT}`、`{g/k}`、`{shared:K}`、`{{PORT}}`、`{{}}`、`{{}}}`、`{PORT`、`{}`、`{ PORT }`、`{"a":1}`、`{a/b/c}`、`{shared:}`、`{SHARED:K}`、空字符串、只有花括号、多引用同一行、UTF-8 偏移。
- 类型转换：int(-42/0/max)、float(1.0/1.5/负)、bool、json(乱序 key 规范化)、array(逗号拼接/空数组)、secret→`ERR_REF_SECRET`（type secret 与 secret flag 两种）、float NaN/Inf。
- 图：多跳 A→B→C、菱形依赖（记忆化/结果正确）、自引用、2/3 节点环、环经绑定项、深度 15 通过/17 报深度、引用数 128/129、字段 64KiB 边界（恰好通过/超 1 字节报错）、总限额。
- 悬空/歧义：`{k}` 单组 OK、双组 `ERR_REF_AMBIGUOUS`、`{g/k}` 消歧、跨项目形态 `{other/x}` 悬空、`{shared:k}` 仅草稿→`ERR_REF_SHARED_UNPUBLISHED`、不存在→`ERR_REF_DANGLING`。
- 共享绑定项被引用为字面量且不二次解析（共享值 `"{PORT}"` 不展开）。
- 诊断排序确定性：同一输入打乱结构顺序（构造不同 group 插入顺序）输出诊断排序一致。
- state.rs 测试：
  - 发布写快照/旁路；再发布无模板版本删除旁路；
  - 回滚复制目标旁路，不按最新共享重算；回滚后再次共享级联按恢复的模板重算；
  - 结构发布过滤旁路（删除字段后其模板消失；被引用字段删除 → Block 拒绝/Warn 继续）；
  - GrayPublish 写 `tpl-gray`，Promote 复制到 `tpl`，Abort 删除；
  - 剪裁版本同时删旁路；
  - 共享 Auto 级联：绑定 + 直接引用 + 同分支多绑定只生成一个版本；Manual 不级联、下次发布生效；
  - 共享发布 Block 预检失败整个命令失败（共享版本号不推进，分支不级联）；
  - 共享删除保护含 template 引用的 409；
  - 无旁路旧分支共享发布仍走旧单键替换（兼容）；
  - 确定性：同一命令序列两个状态机实例快照/旁路字节一致。

命令：`cargo test --workspace`（CI 既有）。

### 8.2 层 2：API 集成（`dsh-api` 内 `#[tokio::test]`，既有测试风格）

- 新预览端点：登录会话/项目管理员本人可读、他项目 403、未登录 401；线性读；返回 resolved_preview 与 diagnostics；secret 输出为 `***`；不改变版本/草稿修订号（前后 GET draft 比较 `draft_rev` 不变）。
- 发布 Block 返回 `ERR_PUBLISH_BLOCKED` + `detail.diagnostics`；Warn 返回成功 + warnings，出错字段保留字面量。
- `list_shared` refs 含 `kind: "template"` 与 `kind: "binding"`；删除共享项 409 文案包含模板引用位置。
- gRPC 测试：解析后的字符串出现在 proto snapshot，secret 仍 `***` 且 masked=true。
- 合同校验：`./scripts/check-contracts.sh` 通过（新增 preview path 被 openapi lint 接受）。

### 8.3 层 3：shell e2e —— `scripts/field-interp-e2e.sh`（建议名）

结构：启动 `defing --dev-single --master-key-file <tmpkey> --http-addr 127.0.0.1:8399`（主密钥用于 secret 场景）；备好 login token、dev token、项目访问令牌（数据面用）；`trap cleanup`。步骤与断言：

**A. 基本装配 + 全入口一致性**
1. 建项目 `interp-proj`；发布结构（组 `app`：`HOST` string、`PORT` int、`PATH` string、`URL` string、`FLAG` bool、`LIST` array、`CFG` json、`PASS` secret；组 `db`：`HOST` string、`DSN` string；组 `sharedv`：`BASE` shared=true string）。
2. 共享库：POST `/api/v1/shared` 建 `BASE_URL` (string) 与 `SHARED_PORT` (int)，发布 `/api/v1/shared/publish`（Auto）。
3. dev 草稿：全局唯一字段值 + 模板：
   - `app/HOST`=`"10.0.0.9"`；`app/PORT`=8080；`app/PATH`="health"；
   - `app/URL`=`"http://{HOST}:{PORT}/{PATH}"` → 期望 `"http://10.0.0.9:8080/health"`（`{HOST}` 因 app/db 同名两组 → 实际用 `{app/HOST}`！脚本改：URL 用 `{app/HOST}`，另加一个断言 `db/DSN` 用 `{db/HOST}`）；再增唯一 key `API_HOST` 用裸 `{API_HOST}` 验证。
   - 绑定 `sharedv/BASE` → `BASE_URL`（通过 `shared_bindings`）；
   - `app/CFG_STR`(新增结构) 引用 `{PORT}`、`{FLAG}`、`{LIST}`、`{CFG}` → 断言精确转换文本；
   - `db/DSN`=`"postgres://{db/HOST}:{shared:SHARED_PORT}/db"`（验证直接共享引用 + int 转换）；
   - `app/ESCAPED`=`"{{PORT}}-{PORT}"` → `"{PORT}-8080"`。
4. 保存草稿（PUT），断言 200；调 preview 断言 `resolved_preview` 精确值与 `diagnostics=[]`。
5. 发布 dev（request_id 固定），断言版本号；发布后断言：
   - `GET /api/v1/projects/interp-proj/branches/dev/config` 各字段精确值；
   - `GET /v1/.../snapshot`（项目 token）JSON 解析后逐字段断言（URL/DSN/ESCAPED/绑定值）；
   - `GET /v1/.../config?format=json` 解析为 JSON 与 snapshot 等价；`format=yaml` 用 python yaml（或 grep 精确行 + 校验 key）；`format=toml` 用 python tomllib；`format=env` 断言 `URL="http://10.0.0.9:8080/health"`（按 env 引号规则）与 `DSN=postgres://...`；
   - watch：先启 SSE 后用唯一 request_id 触发再发布（参照 dev-single-demo 有界重试），断言事件 `changes` 中含 `URL` 解析后的值；
   - gRPC：用现有 grpcurl/SDK grpc 脚本或测试客户端断言同值（至少 SDK 层覆盖）。
6. Secret：`PASS`=`"S3cr3t!"`；`/snapshot` 与 gRPC 断言 `***` 且非 `S3cr3t!`；`/config` 带项目 token 断言解密含 `S3cr3t!` 仅该字段；审计/服务日志 grep `S3cr3t!` **不得出现**（`/api/v1/audit` 响应与日志文件）。

**B. 共享项更新 Auto 级联（核心镜头）**
1. 发布 `BASE_URL` v2 = `"https://api.example.com"`，断言响应 events 含 `SharedCascade` 针对 dev；dev 版本号 +1（同分支多依赖同 key 只 +1）；`/snapshot` 中 `app/URL`...（不依赖 BASE_URL 的 URL 值不应变——注意 URL 不含 shared；断言 `sharedv/BASE` 绑定值变成新值；再加一个字段 `app/PUBLIC`=`"{shared:BASE_URL}/v1"` 断言级联后变 `"https://api.example.com/v1"`）。
2. 发布 `SHARED_PORT` v2=9090，断言 `db/DSN` 级联为 `...:9090/db` 且旧版本 v(rollback 目标) 仍含 8080 源值（历史不变）。
3. 再次发布相同值（无实质变化）行为按设计记录（仍产级联版本，diff 为空或按实现；断言不报错、版本推进符合约定）。
4. 添加到模板的多跳：`app/URL2`=`"{PUBLIC}/health"`（PUBLIC 引用 BASE_URL）→ 发布后 `https://api.example.com/v1/health`；再发 BASE_URL v3 → 级联更新 URL2（验证间接依赖）。
5. 共享级联不影响分支草稿：先保存 dev 草稿 `app/PATH`=`"new"`（未发布），再做 BASE_URL v4 发布；断言活动快照用含旧 PATH 的已发布模板重算（不出现 "new"），草稿仍保留 "new"。

**C. Manual 模式**
单独启动（或复用 CLI 参数 `--shared-cascade manual`）第二个实例端口 8398：同 A 建项目绑定+直接引用，发布共享新值后断言分支版本 **不变**、快照仍旧值；随后分支再次 PUT 草稿并发布，断言采用最新共享值。

**D. 回滚 / 灰度**
1. dev 现在多次版本：rollback 到 A 阶段版本，断言 snapshot/config 回到当时解析值（不按最新共享重算）；发布共享新值，断言 Auto 级联基于回滚恢复的模板重算（新快照出现新共享值且模板结构正确）。
2. gray-publish 带新 `app/PATH` 模板：带 `X-Dsh-Instance` 的 snapshot 返回解析后的灰度值、无身份返回稳定版；gray-promote 后稳定版=灰度解析值，且后续共享级联能重算（`tpl-gray` 已复制）；gray-abort 丢弃。

**E. 错误与边界（发布拦截）**
逐项：保存草稿成功 → 发布期望 HTTP 409（或既有 publish blocked 码）且 `detail.diagnostics` 含对应 code：
- 循环：`A="{B}", B="{A}"` → `ERR_REF_CYCLE`，chain 包含两节点；
- 自引用；
- 悬空项目字段；
- 悬空共享项 `{shared:NOPE}`；
- 共享草稿未发布 `{shared:DRAFT_ONLY}` → `ERR_REF_SHARED_UNPUBLISHED`；
- 歧义 `{HOST}`（两同名组）→ `ERR_REF_AMBIGUOUS`，提示 `{app/HOST}`；
- secret 目标 `app/PASS_REF="{PASS}"` 与 `"{shared:SECRET_SHARED}"` → `ERR_REF_SECRET` 且响应/日志不含密钥明文；
- 深度超过 16、单字段 129 引用、解析后 64KiB+1（用 python 生成）；
- 跨项目：建另一个项目 `templated` 的字段名，在 interp-proj 写 `{other-proj/key}` → 悬空。
- 共享变量 Warn 模式验证（必要时另起 `--publish-policy warn` 实例，或既有 g1 脚本参数）：发布成功、响应 warnings 列出诊断、快照中出错字段等于原模板字面量。
- 删除共享项：当存在 `{shared:KEY}` 模板引用时 DELETE `/api/v1/shared/KEY` → 409，message/detail 含项目/分支/字段与 kind=template；解除模板引用后再删成功。共享类型改 secret 发布被拦截（预检 `ERR_REF_SECRET`）。
- 结构发布：删除被 `{PATH}` 引用的字段后发布结构 → Block 409；保留字段先清模板草稿再发布成功。

**F. 升级兼容（无旁路旧数据）**
用 shell 直接构造/模拟：通过 API 无法造旧数据，可在 core 单测覆盖；或 e2e 中发布一个“无模板版本”后检查快照正常且 `tpl/` 不存在（通过重启/无访问手段，用单测即可）。e2e 至少断言：纯字面量发布后配置查询不受影响、无 `{}` 文本被误解析。

脚本末尾输出 `PASS/FAIL` 汇总，任一断言失败非零退出。

### 8.4 层 4：UI e2e —— `scripts/ui-e2e-field-interp.js`（CDP，参考 `ui-e2e-fill-branch.js`）

- 启动带主密钥的 dev-single（独立端口，如 8397）。
- 建项目/结构（含 string 字段与 shared 项）、共享库 `BASE_URL`。
- 打开草稿页：在字符串字段输入 `http://{HOST}:{PORT}/{PATH}`：
  - 等待防抖后断言预览区域出现解析后的 URL（读取 DOM 文本）；
  - 点击引用助手，选择 `{shared:BASE_URL}` 断言插入到输入框光标处；
  - 输入循环引用 `{A}`/`{A}` 或 `{self}` 断言诊断行出现 `ERR_REF_CYCLE` 文案且字段高亮；
  - 点击保存草稿 → toast 显示 warnings（若有）；点击发布 → 若 Block 错误弹窗列出诊断路径/token；
  - 修复后发布成功，配置页/草稿 active 值显示解析结果；
  - 共享页：行内「N 处」徽章悬浮/点击文案含「模板引用」；删除被模板引用项弹出拒绝提示（含位置）；共享 string 值输入区提示字面量说明；
  - 结构页 string 行提示文案存在，勾选「引用共享」提示存在。
- 断言方式：CDP `Runtime.evaluate` 读取指定选择器 textContent/属性，逐条 PASS/FAIL；与既有脚本同一框架。

### 8.5 层 5：SDK 契约 —— `scripts/sdk-field-interp-test.sh`

基于 `sdk-contract-test.sh`/现有 TS/Go/Python 示例：建结构含 `url` 模板字段与 secret，发布后三语言 SDK `get` 断言 `url == "http://.../..."`；gRPC 客户端断言 secret 字段为 `***` 且 masked 标志一致；Python/TS/Go 的 watch 收到事件后重放的快照值一致。命令沿用仓库已有 SDK 构建方式（`cargo build` 后运行各 SDK 测试二进制/脚本），加入 CI。

### 8.6 CI 门禁清单

1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test --workspace`（含 §8.1 新单测）
4. `./scripts/check-contracts.sh`（新增 openapi path 校验）
5. `cargo build -p dsh-cli` 后顺序运行：既有 `scripts/sdk-contract-test.sh`、`scripts/sdk-grpc-contract-test.sh`、`scripts/dev-single-demo.sh`、`scripts/gray-demo.sh`、`scripts/g1-policy-demo.sh` + **新增** `scripts/field-interp-e2e.sh`（含 Auto/Manual/错误/回滚/灰度/secret 泄漏扫描）、`scripts/sdk-field-interp-test.sh`、`node scripts/ui-e2e-field-interp.js`（若 CI 有无头 Chrome 才跑 UI；无则本地门禁并在 CI 标注条件运行）。
6. 可选：对 `scripts/field-interp-e2e.sh` 做两次重复运行验证幂等/无端口残留。

---

## 9. 风险与工作量预估

### 9.1 风险表

| 风险 | 影响 | 缓解 |
|---|---|---|
| 存量字符串里含恰好合法的 `{KEY}`（原意字面量）升级后发布被拦/被展开 | 中：行为变化 | 升级前草稿预览/文档迁移说明；`{{KEY}}` 转义；`--publish-policy warn` 过渡；旧版本不回溯解析 |
| 旁路 `tpl/` 与快照不同步（回滚/结构发布/裁剪遗漏） | 高：级联用了错误模板 | 集中旁路生命周期辅助函数 + state 单测覆盖每个版本产生路径 + 剪裁/恢复测试；旁路缺失安全降级为字面量/旧级联 |
| 共享发布依赖扫描成本（项目×分支×旁路读） | 中：大规模集群发布变慢 | 仅扫活动版本含旁路分支；后续可加反向索引；同批去重减少版本 |
| 共享发布预检失败原子性依赖状态机 pending 语义 | 中：可能半写 | 先只读重算全部依赖并收集诊断，零写入后才 `save_pending`；单测验证失败后共享版本号/分支版本均不变；集群 Raft apply 同样保证 |
| 共享级联与分支草稿/灰度交互误用未发布数据 | 中：泄漏草稿 | 级联只读 `tpl/` 活动版本旁路，不读 `value_draft`；灰度快照不参与级联（语义写入文档 + 测试） |
| secret 通过转换/诊断/日志泄漏 | 高 | 源头禁止引用 secret；诊断只含 token 不含量；预览掩码；e2e grep 断言明文不在日志/审计/响应 |
| 滚动升级混跑旧节点不写旁路 | 低-中 | 版本兼容降级；文档声明新功能需全集群升级；数据格式向后兼容 |
| Float/Json 转换跨版本 Rust 序列化差异 | 低 | 自行规范化（递归排序 JSON）；单测固定期望字节 |
| UI 预览请求频繁/竞态（快速输入、切分支） | 低 | 防抖 + 请求序号丢弃过期响应；切分支清空缓存；整分支一次请求 |
| 共享项类型改 secret 后既有模板引用突然失败 | 中：用户困惑 | 共享编辑确认文案 + Auto 预检拦截并给出具体引用位置；预览先可见 |

### 9.2 工作量预估（1 名熟悉仓库的工程师，含测试）

| 项 | 估算 |
|---|---|
| `interpolate.rs` 解析核心 + 单测（语法/图/转换/限额） | 2.5 人日 |
| `state.rs` 集成（旁路生命周期、发布/灰度/回滚/结构/共享级联预检/删除/剪裁/兼容）+ 单测 | 3 人日 |
| `dsh-api` 预览端点/错误结构/refs kind/openapi 增量 + 集成测试 | 1.5 人日 |
| Admin UI（引用助手/预览诊断/发布错误/共享页/结构提示） | 2 人日 |
| e2e 脚本（shell/UI/SDK）与 CI 接入 | 2 人日 |
| 文档（新文档 + 更新 03/06/08 + 迁移指南） | 0.5 人日 |
| 缓冲（评审/联调/集群确定性手工验证） | 1 人日 |
| **合计** | **约 12.5 人日** |

---

## 10. 决策记录（写实现时可回看）

- D4-1：解析在状态机 apply 内完成（发布/灰度/共享级联），读路径零改动；快照对外形状不变。
- D4-2：引用命名 `{key}`、`{group/key}`、`{shared:key}`；`/`、`:` 为现有 key 字符集禁用符，无歧义；不支持的 `{...}` 按字面量保留以保兼容。
- D4-3：共享值字面量、不作为模板；共享项可经“绑定”或“直接引用”进入项目；两种依赖都纳入级联与删除保护。
- D4-4：secret 任何形式都不可被引用（源头拒绝），状态机永不解密。
- D4-5：模板旁路 `tpl/`/`tpl-gray/` 为内部 KV，仅含模板版本写入，随版本生命周期复制/过滤/清理；旧版本无旁路按字面量兼容。
- D4-6：共享发布 Auto 先预检再原子写入，按 (project,branch) 去重级联；Manual 不级联。
- D4-7：校验门禁在发布/灰度/共享预检/结构发布（沿用 `PublishPolicy` Block/Warn）；草稿保存与预览只做非阻塞诊断。
