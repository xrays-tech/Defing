# 方案 2：读取/输出时解析派 —— 快照存原始模板、输出统一解析

> 镜头：**读取/输出时解析派**。快照（版本/diff/checkpoint/灰度/draft）**只存原始模板字符串**；
> 在 HTTP 渲染、snapshot、gRPC、SSE/watch、Admin UI 预览、SDK、导出等**每一个输出口**
> 调用同一个纯函数解析层装配出结果。核心目标是让`{field}`引用**无需重新发布模板项**即可
> 随读到的数据源得到最新结果，同时不改变既有快照/diff/回滚/灰度的存储格式。
>
> 本文只做设计，不改源码。

---

## 0. 方案名与核心取舍

**方案名**：读取/输出时解析（Read/Output-time Interpolation，代号 R-Interp）。

**一句话模型**：

```
草稿/快照(不可变原始值，String 里存 "http://{host}:{port}/{path}")
        │
        ├─ 管理面草稿/结构接口 ──────────► 原样返回模板（可编辑）
        ├─ 版本 diff / 备份 dump ─────────► 原始快照（模板，不含明文秘密）
        │
读取路径（HTTP/gRPC/SSE/UI/SDK/CLI 输出）
        ▼
  dsh-core::interpolate::resolve_snapshot()
    输入：所选版本的原始 SnapshotMap
        + Structure（哪些 key 是 string、shared 标记）
        + 共享库当前已发布项（live 视图）
        + SecretResolver（仅 reveal 上下文才解密）
        + AccessMode（Masked / Reveal）
    输出：解析后的 SnapshotMap + 每项错误/secret_derived 元数据
        ▼
  格式渲染 / JSON 输出 / proto 转换 / SSE change 转换
```

**三条不可妥协的边界**：

1. **存储层永不写入解析结果**：`Value::String` 原文即模板；版本快照、diff、checkpoint、
   灰度快照、回滚新版本、备份 dump 完全沿用现有结构，**不新增快照字段、不改快照编码**。
2. **输出层只有一个解析实现**：所有入口必须经过 `dsh-core::interpolate`，禁止各 handler
   各自 `replace`。输出侧的一致性靠"单一纯函数 + 入口清单断言"保证。
3. **状态机 apply 只做确定性校验，绝不解密/不读墙钟/不读请求**：校验时只解析模板结构、
   依赖图、引用存在性/类型/限额；secret 内容不参与解析（secret 永不作为模板解析），
   reveal 解密只发生在 API 读路径。

**与方案 1（发布时物化）的核心差异**：

| 维度 | 方案 1 发布物化 | 本方案（读取/输出解析） |
|---|---|---|
| 快照内容 | 已解析结果 | **原始模板** |
| 引用值更新 | 需重发模板项或级联新版本 | 读到此版本的新值自然生效；模板项无需重发 |
| 共享 `{shared:KEY}` 更新 | 级联/下次发布固化 | **读取时取共享库最新已发布值（live）** |
| 历史版本/回滚 | 冻结当时解析结果 | 本地引用冻结在目标版本；**共享引用仍跟随最新（文档化的例外）** |
| 发布校验 | 必须完整物化 | 仍完整校验（Block/Warn 不放松），但快照只落模板 |
| 读性能 | 零解析成本 | 每次输出 O(节点+边+展开长度)，可用缓存优化 |

> 本方案明确接受一个语义取舍：**存储快照不可变，但"渲染输出"不是版本冻结的**——尤其
> `{shared:KEY}` 是 live 视图。若产品要求历史版本逐字节可复现，应选方案 1 或方案 3；
> 本方案把"最新值"放在第一优先级，并在文档/响应语义中明确标注。

---

## 1. 设计问题 1：语法与作用域

### 1.1 参与字段（哪些类型/字段解析）

| 值类型 | 是否作为模板解析 | 可作为引用源 | 说明 |
|---|---|---|---|
| `string` | **是** | 是（原文字符串，可含嵌套模板） | 需求主体："凡是字符串类型填写的字段" |
| `int` / `float` / `bool` | 否 | 是（转成十进制/布尔文本） | 本身不是模板，避免 JSON/数字歧义 |
| `json` | 否 | 是（规范 JSON 文本原样） | JSON 文本不解析花括号，防误伤 |
| `array` | 否（元素也不解析） | 是（`join(",")`） | 数组来源转换见 §3 |
| `secret` | **否（永不解析）** | 是（仅表达式中的转换，见 §3 安全规则） | secret 密文/明文都不当模板 |
| 共享项 `string` | 是，但**仅共享作用域**（只能引用 `{shared:KEY}`） | 是 | 共享库无项目上下文，禁止项目字段引用 |
| 结构标记 `shared=true` 的引用项 | 值来自共享库；若共享项为 string，按共享作用域解析 | 是 | 既有 shared 绑定/级联语义保留（见 §2.4） |

- 只有 **项目已启用模板开关** 且该字段 `ItemDef.ty == String` 时才解析（开关见 §5.1）。
- `ItemDef.validate`（若未来启用的正则校验）在**解析前**对原文做语法校验，在**解析后**对
  结果做业务校验；本轮仅记录此顺序约定，不改 validate 语义。
- 描述字段、键名、分组名、注释、审计 detail **不解析**。

### 1.2 引用命名空间（解决组内/跨组/共享同名）

语法禁止用 `.` 作组/项分隔（key 本身允许 `.`），用 `/` 与 `:` 作保留分隔符（现有
`valid_key_name` 已禁止 `/`，`:` 也从未允许）：

| 形式 | 含义 | 解析顺序 / 冲突规则 |
|---|---|---|
| `{name}` | 非限定引用 | ① 同组内 item.key 精确等于 name（大小写敏感）；② 否则项目内**所有组**中 key 等于 name 的项**唯一**一个；③ 否则已发布共享项 key 等于 name 唯一一个；④ 0 个 → `ERR_TEMPLATE_UNKNOWN_REF`；②或③多于 1 个 → `ERR_TEMPLATE_AMBIGUOUS_REF`（错误列出候选组） |
| `{group/key}` | 指定项目分组项 | 精确匹配 `(group, key)`；不存在 → UNKNOWN_REF。`/` 左右不得为空；group 名为 `shared` 时仍指项目组（共享必须用冒号形式） |
| `{shared:KEY}` | 共享库已发布项（**live 最新已发布值**） | key 全局唯一；未发布/不存在 → UNKNOWN_REF；草稿不参与解析（只读已发布） |
| `{name}` 同时命中同组项与共享项 | — | 同组项优先（局部优先，共享兜底；可用 `{shared:name}` 显式取共享） |
| `{name}` 命中跨组唯一项且共享也有同名 | — | 项目项优先；显式共享用 `{shared:name}` |

**作用域隔离**：
- 项目字符串模板作用域 = 本项目当前读取版本的 item + 共享库（显式 `shared:` 或裸名兜底）。
  **不支持跨项目引用**（需求只说"项目内 + 共享字段"；共享字段是跨项目复用唯一通道）。
- 共享库字符串模板作用域 = 共享库自身。出现 `{name}`（不带 `shared:`）或 `{g/k}` →
  保存共享草稿时返回 `ERR_TEMPLATE_SHARED_SCOPE`（防止共享项依赖某个项目，破坏跨项目复用）。
- 共享库 key 与项目 key 同名不冲突（不同命名空间）。

### 1.3 转义、字面量与边界格式（完整规则表）

解析器是**手写线性扫描器**（不依赖正则回溯），规则固定、无歧义：

| 输入片段 | 解释 | 校验期 | 输出 |
|---|---|---|---|
| `{{` | 转义：字面 `{` | 通过 | `{` |
| `}}` | 转义：字面 `}` | 通过 | `}` |
| `{{{name}}}` | `{{` + `{name}` + `}}` → 字面 `{` + 值 + 字面 `}` | 通过 | `{value}` |
| `{{}}` | `{{` + `}}` → 字面 `{}` | 通过 | `{}` |
| `{}` | 空引用（`{` 后紧跟 `}`，非名字起始） | 按字面量处理 | `{}` |
| `{` 后接非名字起始字符（空白、引号、`:`、`/`、`{`、`}`、非 ASCII 等） | 按字面 `{` 输出（如 JSON `{"a":1}`、`{ foo }`） | 通过（兼容旧数据） | 原样字面 |
| `{name` / `{g/k` / `{shared:x`（`{` 后是合法名字起始，但直到字符串结束/遇到空白/非法字符都未出现 `}`） | 未闭合引用 | **语法错误 `ERR_TEMPLATE_UNCLOSED`**（保存/发布拒绝）；读取兜底原样输出 | 原样 |
| `{name}` 中出现非法字符（如 `{a b}`、`{host!}`） | `{` 后名字起始合法但中途遇非法字符且未闭合 → 语法错误；若遇到的是非名字起始且无闭合，见上条 | 语法错误 | 原样 |
| `}`（未配对） | 字面 `}`（除 `}}` 转义） | 通过 | `}` |
| 大小写 | **大小写敏感**：`{PORT}` ≠ key `port` | 未匹配则 UNKNOWN_REF | — |
| 名字字符集 | `[A-Za-z0-9._-]+`；限定形式 `[A-Za-z0-9._-]+/[A-Za-z0-9._-]+`；共享 `shared:[A-Za-z0-9._-]+` | 与 `valid_key_name` 一致 | — |
| 内部空白 | `{ port }` 中 `{` 后是空格 → 非名字起始 → 整段按字面 | 通过 | 原样 |
| 空字符串值 | 字面空串 | 通过 | `""` |

> 兼容性说明：`{"a":1}`、`http://x/{id}` 这类含 `{` 后非名字字符的旧数据按字面保留；
> 但旧数据里若已有 `{PORT}` 且项目恰好有 `PORT` 字段，启用开关后会被解析——因此用
> **项目/结构级 opt-in 开关**（§5.1）隔离，默认不改变旧项目行为。

**语法 EBNF（参考实现）**：

```
template   := segment*
segment    := "{{" | "}}" | ref | text_chunk
ref        := "{" ref_expr "}"
ref_expr   := name
            | name "/" name
            | "shared:" name
name       := [A-Za-z0-9._-]+
text_chunk := 除 '{' 和 '}' 之外的任意字符
```

（`{` 后不匹配 `{{` 也不匹配 `ref_expr` 起始时退化为字面 `{`；`}` 不匹配 `}}` 时写作
字面 `}`。实现用一个确定性状态机，O(n) 扫描。）

---

## 2. 设计问题 2：解析时机与"最新值"语义

### 2.1 时机选择：只在读取/输出时解析（不混合）

- **保存/发布**：只做**语法 + 依赖图 + 引用目标存在性 + 环/深度/大小校验**；快照里写入的
  仍是原始模板（`apply_publish`、`apply_gray_publish`、`apply_rollback`、`cascade_to_branch`
  均不调用"展开"，只调用"校验"）。
- **读取/输出**：唯一解析入口 `resolve_snapshot`（§4.1），所有输出口必须调用。
- **草稿**：保存原文；预展时用"草稿覆盖视图"解析，不落盘解析结果。
- **不采用"读时再写回快照"的混合策略**：读写分离，读路径绝不触发 Raft 写。

### 2.2 数据源与`最新值`定义（按场景矩阵）

设读取目标版本为 `V`（`version=0` 时为 active_version；灰度命中时为 gray 快照；显式
`version=N` 时为版本 N）：

| 场景 | 模板来自 | 本地 `{key}`/`{g/k}` 解析源 | `{shared:KEY}` 解析源 | 输出结果是否随其他变更即时变化 |
|---|---|---|---|---|
| 当前活动版 `/snapshot`、`/config`、gRPC（`version=0`） | active 快照原始模板 | **同一读取快照**中的原始值（版本 V 的值） | **共享库当前已发布值（live）** | 发布含目标项的新版本后，读取最新版本立即得到新结果；模板项无需重发；共享发布后立即生效（含 Manual 模式） |
| 显式历史版本 `version=N` | 版本 N 快照原始模板 | 版本 N 的值（不建议也没有"跨版本取最新"） | 共享库当前已发布值（**live，文档化例外**） | 本地结果可复现版本 N；共享部分跟随最新（§6 风险 R2） |
| 灰度发布快照 `gray-snap/{seq}` | 灰度快照模板 | 灰度快照内值 | 共享库当前已发布值（live；稳定/灰度一致看到最新共享） | 灰度内修改目标值→灰度客户看到灰度值；共享更新两边同时看到 |
| 灰度转正 `GrayPromote` | 灰度快照原样写入 v/ | 新版本值 | 同左 | — |
| 回滚 `Rollback` | 目标历史版本快照模板+值原样写入新版本 | 新版本（即目标版本）值 | 共享库当前最新（live） | 本地值恢复目标版本；共享仍 live |
| 共享绑定项（`ItemDef.shared=true`） | 既有物化值进快照（**保持 Auto/Manual 级联现状**，兼容现有 `materialize_resolved` 行为） | 快照内该值；若其为含模板的共享 string，按共享作用域解析 | 共享作用域 `{shared:KEY}` live | Auto：共享发布→cascade 新版本；Manual：下次发布才换绑定值（**绑定项行为不变**） |
| 字符串模板里的 `{shared:KEY}` | 模板原文在项目快照 | — | **live 最新** | **Manual 模式也立即生效**（不依赖 cascade；这是本方案对"共享最新值"的核心增益） |
| 草稿预览 `draft/preview` | 已发布快照叠加草稿更新/绑定后的原始模板 | 叠加视图中的项目值（含草稿目标值） | 共享库当前已发布值（live） | 草稿保存即可预览，不需要发布（仅管理员，不对外） |
| 共享字符串内部 `{shared:OTHER}` | 共享项原始模板 | — | 共享库当前已发布值 live | 共享发布后立即生效 |
| 草稿编辑页/结构页展示 | 草稿/结构原始值 | — | — | **故意显示原文模板（可编辑）**，不显示解析结果（预览区才显示） |
| 版本 diff / 版本历史界面 | 两版本原始快照 diff | 展示时按本方案解析（masked） | live | 仅展示层解析；API `diff` 返回逐项解析后的 masked 值 |
| `dsh admin snapshot` 备份 dump | 原始 KV | — | — | **不解析**（备份/恢复必须原样，不能把模板/密文展开落盘） |

**"最新值"如何成立（关键场景）**：

1. 项目内：v2 发布 `port=6379`、`url="http://{host}:{port}"`；v3 只改 `port=8080` 并发布
   （`url` 的草稿/快照值仍是原模板，因为快照整表复制旧模板）；读取 v3 active 时
   `resolve(url)` 取 v3 的 `port` → `http://...:8080`。**无需重新编辑/发布 `url`**，
   这就是读取时解析对"最新值"的直接收益（发布时物化派若快照只保存当时结果，则需要把
   `url` 一起重写或重建版本）。
2. 共享：`{shared:BASE_URL}` 在读取时调 `get_shared("BASE_URL")`（已发布项），共享发布
   v2 后下一次输出立即是新值——**即使节点配置 `--shared-cascade manual` 且未产生新分支版本**。
   （对比：`ItemDef.shared` 绑定项仍遵循既有 cascade 语义，避免破坏现有共享绑定契约/事件流。）

### 2.3 各输出入口的一致性清单（必须全部走解析层）

| 入口 | 当前代码位置 | 处理方式 |
|---|---|---|
| `GET /v1/projects/{p}/branches/{b}/snapshot` | `dsh-api` `snapshot()` | `get_config_resolved` → `resolve_snapshot(access=Masked)` → `apply_secret_policy`（不再二次改写）→ `plain_groups` |
| `GET /v1/projects/{p}/branches/{b}/config?format=` | `render_config()` | 取版本 → `resolve_snapshot`（`reveal=q.reveal || data_ok` 决定 AccessMode；masked 时 secret 引用替换为 `***`；reveal 时用 `SecretResolver` 解密并照旧写 `config_reveal` 审计）→ `Renderer.render` |
| `GET /api/v1/projects/{p}/branches/{b}/config`（管理面） | `admin_config()` | 稳定路径 `get_config` → `resolve_snapshot`（reveal 参数 + 审计 `config_reveal`）→ `plain_groups` |
| 管理面分支详情/对比/promote 预览 | `branch_detail()`、`branch_diff()` 等 | 读路径统一经解析层（masked）；`branch_detail` 中当前手工 `***` 的 secret 展示保持，模板 string 用解析结果 |
| gRPC `GetConfig` / `GetItem` | `grpc.rs` | 读路径解析（`Masked`），`value_to_proto` 中 `secret_derived` 的 string 也置 `masked=true`；secret 仍 `***` |
| gRPC/HTTP `Watch` 的 `changes[].new_value` | `grpc.rs`/`watch_sse` | 稳定版本事件按事件版本快照解析后 masked 输出（API 扇出层转换）；`gray=true` 事件保持既有 SDK 契约"无条件重拉 /snapshot"，其 changes 为原始模板（文档标注） |
| Admin UI 配置预览 | `app.js` 调 `/v1/.../config` | 自动走解析层；草稿页新增"解析预览"调新端点（§4.2） |
| Admin UI 草稿编辑/版本页 | `app.js` | 编辑框显示原文模板；预览/版本详情显示解析结果；错误徽章展示 |
| SDK TS/Go/Python | `sdk/*` | 只消费 HTTP/gRPC 输出（已解析）；watch 回调契约补充：gray 事件后必须重拉 snapshot；不需要客户端解析模板（明确"服务端解析"，SDK 不引入模板引擎） |
| CLI/导出/构建脚本 curl | `docs/08-curl`、`dsh` | 走 `/config`；`dsh admin snapshot` 是备份不解析 |
| 指标/日志/审计 | 全局 | 日志/错误/审计 detail 不写解析后的值（防 secret 泄漏），只写 item 名、reject code、ref 名 |

### 2.4 与共享绑定/级联（Auto/Manual）的关系

- **既有 `ItemDef.shared=true` 绑定项**：保持现有 `materialize_resolved`（发布时把共享值
  写入快照）+ `cascade_to_branch`（Auto 级联产生 `SharedCascade` 版本；Manual 等下次发布）
  **完全不变**；这是兼容层，避免改动共享绑定事件/SDK/gray 语义。
- **字符串模板里的 `{shared:KEY}`**：不经过绑定、不走 cascade；读取时直接读共享库**当前
  已发布项**。它不属于 `shared_bindings`，但会被 `shared_usage` 扫描（扩展为扫描项目
  快照/草稿中的所有字符串模板），因此：
  - `SharedDelete`：若 key 被任一项目任一分支模板引用（含草稿？发布值必扫；草稿值给
    警告或同样拦截，见规则表）→ 拒绝删除，错误列出引用位置（与现有绑定删除守卫同形）。
  - Admin UI 共享库"被绑定处数"增加"模板引用处数"。
  - 共享项类型变更：模板里引用按转换规则动态适应，**不产生绑定失配**；但若引用目标是
    secret 且输出上下文不可解密，输出 `***` 而不会失败。
- 共享项**草稿**不参与解析（只读已发布），符合"发布后才能被消费"的既有原则。

---

## 3. 设计问题 3：引用目标值类型转换 + secret 安全

### 3.1 类型 → 字符串转换表

| 源类型 | 转换文本 | 规则细节 |
|---|---|---|
| `string` | 原文（**递归解析其模板**） | 嵌套引用展开；见 §4 深度/环检测 |
| `int` | 十进制无符号/符号文本 | `i64` `to_string()`：`6379`、`-1` |
| `float` | 最短往返十进制定点/指数文本 | 统一用 `ryu`/serde_json 最短表示（如 `1.5`、`2.0` 保留为 `2.0` 还是 `2` 需固定：**规定 `format_float` 使用最短表示且整数型浮点输出 `2.0`（Rust 默认 `Display` 对 f64 输出 `2`；为可读与跨语言一致固定为 `serde_json::Number::from_f64` 的最短文本，`2.0` 输出 `2.0`）**；NaN/Inf 不允许进入系统（校验拒绝，兜底输出空串并错误） |
| `bool` | `true` / `false` | 小写 |
| `json` | 存储的规范 JSON 文本**原样**（压缩空格不重排） | 不做二次转义（模板外层是拼接，最终由格式渲染器处理 YAML/TOML/ENV 转义） |
| `array` | `join(",")`（元素按 string 文本直接拼接，不再解析元素内模板） | 空数组 → `""`；如需自定义分隔符本轮不支持（避免 DSL 膨胀） |
| `secret` | Masked 上下文 → 字面 `***`；Reveal 上下文 → 解密后的 UTF-8 明文（非 UTF-8 用 lossy 替换？**规定：非 UTF-8 解码失败按 mask 处理并记 warning，不输出乱码明文**） | 见 §3.2 |

**模板不支持类型强制返回**：`{port}` 永远是文本替换进 string；结果仍是 string（`url`
不会因此变成 int）。对 `int/float/...` 目标字段的写入不受影响（结果字段本身是 string）。

**长度与嵌套**：替换后字符串长度超 `MAX_VALUE_BYTES`(64KB) → `ERR_TEMPLATE_EXPANSION_LIMIT`；
整体展开工作量（累计生成字符数，防 "billion laughs" 式放大）超 `MAX_TEMPLATE_TOTAL_WORK`
（建议 1,000,000 字符/次 snapshot 解析）→ 同错误（§4.3）。

### 3.2 secret 引用安全规则（红线）

1. **secret 值永不被当作模板解析**（密文/明文内花括号不触发引用），因此不存在"secret
   反向引用"图边，也不在 apply 期解密。
2. **Masked 输出（所有无 reveal 权限的入口）**：`{secret项}` / `{shared:SECRET}` 一律替换为
   字面 `***`；包含 secret 的整条 string 结果标记 `secret_derived=true`：
   - HTTP `/snapshot`、`/api/v1/.../config`(默认)、`/v1/.../config`(无 token/无 reveal)：
     输出中 secret 位为 `***`，**绝不出现明文**；
   - gRPC `Value.masked = true`（即使 `type` 是 string，也置 masked，使客户端知道该字符串
     含敏感派生内容）；`GetItem` 同规则。
3. **Reveal 输出（仅授权路径）**：
   - `/v1/.../config` 携带本项目数据面 token（现状：默认解密返回）→ 明文替换 + 现有
     `config_reveal` 审计（detail 记录 `format`、`via`；可加 `interpolated:true`，**不记录值**）；
   - 管理面会话 `reveal=true`（`/api/v1/.../config` 或 `/v1/.../config?reveal=true`）→
     明文 + 现有 `config_reveal` 审计；
   - 草稿预览 `reveal=true` → 需管理员会话，新增审计动作 `draft_preview_reveal`；
   - 项目管理员（PA）仍只能 reveal 自己的项目（沿用 `session_ok` 校验）。
4. **错误/日志/审计**：解析错误消息只含 `{group,key,ref,code}`，**永不含值**；不打印模板
   中间展开结果；写的日志/metrics 只出现计数和 code。审计 detail 绝不写 secret 明文。
5. **存储在快照里的安全**：模板原文写进快照（明文模板不含秘密）；secret 源项仍是
   `Value::Secret(Ciphertext)`，备份 dump/快照复制不会引入新的明文秘密。共享 `{shared:SECRET}`
   的模板同样只存 key 名，明文只存在于共享项密文。
6. **读权限与项目边界**：`{shared:KEY}` 允许读取任意已发布共享项（含 secret 项，masked 下
   为 `***`）；若某项目模板引用了未发布/已删除共享项，发布校验拦截，读取兜底原样模板并
   记错误，不会泄漏任何共享数据。跨项目字段引用**不支持**（无入口）。

---

## 4. 设计问题 4：图算法与健壮性

### 4.1 核心解析层 API（dsh-core 新模块 `interpolate.rs`）

```rust
// server/crates/dsh-core/src/interpolate.rs（新增）
use crate::model::{Structure, SnapshotMap, Value, Ciphertext, SharedItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode { Masked, Reveal }

pub trait SecretResolver {
    /// 只有 AccessMode::Reveal 时才会被调用；实现方为 API 层 Cipher
    fn decrypt(&self, ct: &Ciphertext) -> Option<String>;
}

pub trait SharedLookup {
    /// 返回共享库"已发布"项（None = 不存在/已删）
    fn get_published(&self, key: &str) -> Option<SharedItem>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveError {
    pub group: String,
    pub key: String,
    pub code: &'static str,     // ERR_TEMPLATE_*
    pub detail: String,         // 仅引用名/候选组/深度等，不含值
}

#[derive(Debug, Clone)]
pub struct ResolvedSnapshot {
    pub groups: SnapshotMap,
    /// (group,key) → 是否含 secret 来源（供 gRPC masked 标记）
    pub secret_derived: std::collections::BTreeMap<(String, String), bool>,
    /// 每项错误（读取兜底时非空；发布校验直接返回错误列表）
    pub errors: Vec<ResolveError>,
}

pub struct ResolveRequest<'a> {
    pub snapshot: &'a SnapshotMap,
    pub structure: &'a Structure,
    pub shared: &'a dyn SharedLookup,
    pub secrets: Option<&'a dyn SecretResolver>, // None = 无解密能力，Masked
    pub access: AccessMode,
    pub interpolation_enabled: bool, // 来自 Structure.interpolation；false 时直接拷贝
}

/// 纯函数：给定输入完全确定；不读时钟、不做 IO、不写状态。
pub fn resolve_snapshot(req: &ResolveRequest<'_>) -> ResolvedSnapshot;

/// 仅校验（不产明文值；secret 不需要 SecretResolver）：发布/保存阶段使用。
/// 返回排序后的错误列表（空=通过），供 Block/Warn 策略判定。
pub fn validate_snapshot(req: &ResolveRequest<'_>) -> Vec<ResolveError>;

/// 解析单个模板字符串（草稿保存只做语法校验用；也暴露给单测）
pub fn parse_template(src: &str) -> Result<Vec<Segment>, TemplateSyntaxError>;
```

`validate_snapshot` 与 `resolve_snapshot` 共用同一解析器/图遍历实现：validate 只走
"语法 + 引用解析 + 环/深度/大小预检"，遇到 secret 节点只记录类型不取值；resolve 按
AccessMode 决定是否调用 `SecretResolver`。二者共享错误码与顺序，**不会出现"发布通过但
读取行为不同"的规则漂移**。

### 4.2 图构建与算法

节点 = `(group,key)`（项目快照内存在项，含结构 string 项；非 string 项为叶节点）+
`shared:KEY` 伪节点（共享项；string 共享项内部 `{shared:...}` 也建边）。

1. **解析阶段**：对每个 string 节点 `parse_template` 得到段序列；提取引用（`name` /
   `g/k` / `shared:KEY`）。
2. **解析引用到节点**：按 §1.2 命名空间规则解析；未命中→ `ERR_TEMPLATE_UNKNOWN_REF`；
   多候选→`ERR_TEMPLATE_AMBIGUOUS_REF`；共享作用域越界→`ERR_TEMPLATE_SHARED_SCOPE`。
   目标存在但类型任意均可（转换规则 §3）；若目标为 secret 不建递归边（secret 无模板）。
3. **环检测**：DFS 三色标记（White/Gray/Black），节点访问顺序按 `(group,key)` BTreeMap
   字典序；发现回边立即返回 `{a} -> {b} -> {a}` 路径（从循环中字典序最小节点起头，保证
   错误确定性）；自引用 `a -> a` 记为环 `ERR_TEMPLATE_CYCLE`。
4. **深度**：从每个根节点沿依赖边最长路径深度 > `MAX_TEMPLATE_DEPTH=16` → 报错（错误
   路径列出前 16 层 key；避免栈溢出用迭代栈）。
5. **求值**：按拓扑逆序（或 DFS 后序 + memo）计算每个节点的解析结果：
   - 每个节点仅计算一次（memo `BTreeMap<NodeId, ResolvedNode>`），避免菱形依赖重复展开；
   - 对 string 节点按段拼接：文本段原样；转义段放字面；引用段取目标解析后的字符串缓存
     （string 目标递归、其他类型按 §3.1 转换、secret 按 AccessMode）；
   - 每拼一段检查累计字节 > `MAX_VALUE_BYTES`(64KB) 立即中止该项并报
     `ERR_TEMPLATE_EXPANSION_LIMIT`；累计全局 work 超 `MAX_TEMPLATE_TOTAL_WORK` 中止剩余项
     （未处理项保持原模板并标记错误，已处理项仍输出保证确定性）。
6. **确定性**：所有集合用 `BTreeMap/BTreeSet`；错误按 `(group,key,code,detail)` 排序；
   共享查询只读已发布项且 key 唯一；不依赖 HashMap 遍历顺序；不读时间/随机/请求。**同一
   (snapshot, structure, shared 状态) 在任何节点、任何重放得到逐字节相同输出**。
7. **性能**：N=项目 item 数（≤10000）、E=模板引用数（每值≤64）；复杂度 O(N+E+输出字节)。
   单次读取全量解析在 10k 简单项量级为毫秒级；若需要缓存见 §5.4。

### 4.3 限额（新增到 `dsh-core/src/limits.rs`）

| 常量 | 默认 | 超限行为 |
|---|---|---|
| `MAX_TEMPLATE_DEPTH` | 16 | 发布校验 `ERR_TEMPLATE_DEPTH`；读取兜底该根项原样 + error |
| `MAX_TEMPLATE_REFS_PER_VALUE` | 64 | 保存/发布语法/限额错误 `ERR_TEMPLATE_EXPANSION_LIMIT` |
| `MAX_TEMPLATE_OUTPUT_BYTES` | 65536（复用 MAX_VALUE_BYTES） | `ERR_TEMPLATE_EXPANSION_LIMIT` |
| `MAX_TEMPLATE_TOTAL_WORK` | 1_000_000 字符/次解析 | 超限中止并报 `ERR_TEMPLATE_EXPANSION_LIMIT`（按项记录） |
| 共享链深度 | 计入 MAX_TEMPLATE_DEPTH | 同上 |
| 模板原文长度 | 受既有 `MAX_VALUE_BYTES` 限制 | 草稿保存已有校验 |

### 4.4 校验放置与拦截策略（Block/Warn）

| 阶段 | 校验内容 | 失败行为 |
|---|---|---|
| **DraftUpdate**（草稿保存） | （仅 interpolation 启用时）对更新中的 string 值做**纯语法**检查（`parse_template`、转义、未闭合、单值 refs 数量/静态长度）。**不检查目标是否存在/环/歧义**（目标可稍后在同一/后续草稿补齐；跨项校验放到发布） | 返回 400 `ERR_VALIDATION`（detail 列语法错误）；不写状态。语法错误总是拒绝，不受 publish-policy 影响 |
| **SharedDraftUpdate / SharedPublish** | 共享 string 值只能共享作用域；语法检查；共享发布时做共享内部引用/环/深度校验（对共享草稿集合建图，目标可为同批草稿+已发布） | 保存校验返回 400；发布按 `policy`（Block 拒 422 / Warn 继续并产生 warnings） |
| **Publish / GrayPublish**（apply 内） | 对"草稿合并旧快照+secret 沿用+shared 绑定物化"后的**候选快照**调用 `validate_snapshot`：语法（重跑）、未知/歧义引用、共享缺失、共享作用域、环/自引用、深度、单值输出大小、总工作量预检（用静态上界或模拟展开长度）、`{shared:KEY}` 存在性、共享 string 目标存在性 | 既有 `PublishPolicy`：**Block** = `ERR_PUBLISH_BLOCKED` detail `{errors:[...]}`（422）；**Warn** = 不拦截，`PublishOutcome.warnings` 返回错误列表并照常写快照（模板原文入快照） |
| **PublishStructure** | 结构级校验：`interpolation` 开关字段合法、shared 标记与类型；**不强制校验分支既有值**（开关打开后旧分支值在首次读取可能报错→读取兜底/预览提示）；结构发布若打开开关，返回提示建议管理员先预览（不阻断） | 结构错误按既有 Block/Warn |
| **Rollback** | 目标版本历史快照的模板原样恢复；校验依赖图相对当前结构（结构可能变化）：若旧快照引用了已删除项，回滚不因模板错误被拦截？**规定：Rollback 不新增模板校验拦截**（保持历史可回滚；读取兜底 + 预览报错），并在 rollback 响应 warnings 中返回（若实现可加） | 不拦截回滚（兼容 I6/I9） |
| **Read 兜底** | `resolve_snapshot` 永不 panic：单项错误→该项输出**原模板字符串**（masked 上下文里 secret 只以 `{name}` 占位而非明文，安全）、记 `errors`、指标 `dsh_template_resolve_errors_total{code}`、warn 日志（仅 item/code）；其他正常项仍解析。可选 query `strict=true`（仅 `/config`/`/snapshot?` 不改变默认契约）→ 有错误返回 422 `ERR_TEMPLATE_RESOLVE` detail errors；默认不 500、不打断整份配置输出 | 默认原样兜底；strict 可显式 422 |

**为什么发布阶段还要校验而不仅仅读时兜底**：需求要求可发现错误、发布门禁有意义；
Block/Warn 是既有契约（G1/D35），模板错误（环/悬空/歧义/超限）必须纳入同一策略；
读时兜底只服务于旧数据/结构演进后的残留/共享删除守卫失败等异常路径。

---

## 5. 设计问题 5：演进与兼容、UI、性能、Raft 确定性

### 5.1 兼容开关（旧数据安全阀）

- 在 `Structure` / `StructureDraft` 增加字段：
  ```rust
  #[serde(default)]
  pub interpolation: bool, // 默认 false：旧结构/旧快照/旧日志反序列化=关闭，行为完全不变
  ```
- 新建项目创建初始结构时设为 `true`（新项目默认启用）；旧项目升级后保持 `false`，管理员在
  结构编辑器勾选"启用字段引用（模板）"并发布结构后生效（opening gate）。
- 关闭时：`resolve_snapshot` 直接拷贝输入（除既有 secret 处理），**不解析任何花括号**；
  `/snapshot`、渲染、gRPC 等输出与现状逐字节一致（回归 e2e 必须锁死这一点）。
- **混合版本升级纪律**：命令 `StructureDraftSet` / `StructureDraft` 新增字段需全集群升级
  后再打开开关（与 GlobalAdmin/Gray 的升级纪律一致，写入命令/快照字段的老节点忽略未知
  字段会导致状态分叉）；文档写入 deployment 注意。

### 5.2 契约/schema 变更需求

| 契约 | 是否变化 | 具体 |
|---|---|---|
| `proto/config.v1.proto` | **不需要改消息字段**（Value 已有 `masked` 字段；ConfigSnapshot 不变） | 若 watch 增加字段则不需要；SDK 仅新增契约说明（gray 事件重拉） |
| `api/openapi.v1.yaml` | 小改动 | Structure/StructureDraft schema 增加可选 `interpolation: boolean`；新增草稿预览端点 `POST /api/v1/projects/{p}/branches/{b}/draft/preview`（可选实现）；补充 `/config`、`/snapshot` 的解析语义说明（响应结构不变） |
| `schema/storage.v1.schema.json` | 小改动 | `Structure`/`StructureDraft` 增加 `interpolation`（非 required，默认 false）；`AuditEntry.action` 枚举若审批新动作 `draft_preview_reveal` 则同步（现有 check-contracts 断言枚举存在性/特定项，新增需同步） |
| 快照/版本/diff 编码 | **无变化** | SnapshotMap/Value/VersionRecord 不变；diff/checkpoint 兼容旧数据；无需迁移 |
| 命令日志 | 仅 `StructureDraftSet`/`StructureDraft` 可选字段（serde default） | 旧日志重放兼容；升级纪律见上 |
| SDK | 无协议变更 | TS/Go/Python 不需要模板引擎；补文档/契约测试断言输出已解析、masked 规则、gray 重拉 |

### 5.3 Admin UI 交互

- **结构页**：项目级开关"启用字段引用（模板）"（随结构草稿保存/发布）；string 项说明
  文案提示 `{key}` / `{group/key}` / `{shared:KEY}` / `{{ }}` 转义。
- **草稿页**：编辑框仍展示原始模板（不可把解析结果写回输入框，否则再次保存会破坏模板）；
  每行/预览区显示解析后的只读结果（默认 masked；"明文显示"复用现有 reveal 通道并审计）；
  新增"解析预览"按钮调 `draft/preview`，展示 `errors/warnings`（环/未知引用/歧义/超限，
  错误消息只含 key/ref/code）；保存草稿时语法错误在对应字段标红（后端 400 返回）。
- **版本页/diff**：展示解析后的 masked 结果（或切换"原始模板"只读视图）；回滚后提示
  "共享引用为实时值"。
- **共享库页**：共享值 string 输入提示只能 `{shared:KEY}`；列表引用计数合并显示绑定处数 +
  模板引用处数；删除被模板引用的共享项时给出具体项目/分支/项位置并要求先移除模板引用。
- **防 XSS**：解析结果与错误文案仍经现有 `esc`/`textContent` 渲染；解析错误 detail 仅
  ASCII key/ref（`valid_key_name` 已封死危险字符）。

### 5.4 性能与缓存

- 默认（v1）**不缓存**，每次输出解析：典型项目（几十~几百项）解析耗时可忽略；最坏 10k
  items × 1 模板引用 = ~10k 边，O(N+E) 遍历 + 字符串拼接在微秒~毫秒级，加输出大小限额
  最多几十 MB 工作上限（`MAX_TEMPLATE_TOTAL_WORK`）。
- 若基准超预算，引入进程内**只读缓存**（不参与 Raft）：
  key = `(project, branch, snapshot version 或 gray seq, structure_version, shared_fingerprint, access_mode)`；
  `shared_fingerprint` = 所有被引用共享 key 的 `(version, hash(value))` 组合（或共享发布全局
  epoch 计数）；任何 publish/gray promote/abort/snapshot install/restore 时清空/epoch++。
  缓存只缓存 `ResolvedSnapshot` 的 masked 结果（不缓存 reveal 明文？reveal 结果不缓存，
  避免内存中长期驻留明文 secret；可只缓存 masked + 按需 reveal 重算）。
- 存储：快照大小与现状相同或更小（模板原文通常短于完整 URL 等展开值）；无额外持久键
  （除非实现草稿预览审计，走既有 audit 前缀）。
- 读锁持有：解析应在读取原始数据后释放状态锁再解析/渲染（避免持锁做长字符串计算阻塞
  apply）；API 层拷贝快照副本代价可控（现有代码已在锁内 clone groups），实现时把
  `resolve_snapshot` 放在锁外，共享 lookup 所需项在锁内一次性取出。

### 5.5 Raft apply 确定性检查清单

- apply 内调用 `validate_snapshot`：输入全部来自状态机已复制状态（structure、draft、
  snapshot、shared 已发布项）；不调用 `Cipher`/解密、不读请求头、不读墙钟、不读随机数；
  secret 节点只判类型，不取明文；共享查找是 `sm.get_shared` 纯状态读。
- 错误顺序固定（BTree 排序），同一命令在任何节点产生相同的 `ApplyOutcome`（成功/错误
  code/detail 一致）与相同快照写入字节（模板原样）。
- 读路径解析不写状态、不产生日志，不参与 Raft；`ReadMode::Linear` 下先 `#` 线性读门控
  再解析（复用现有 `linearized_read`），Stale 模式下 follower 可能滞后最新 shared 值——
  这是既有读一致性模型，文档注明"live 共享值受节点读模式影响"。
- 集群快照 install / restart 重放：快照只有原始模板，重放后首次读取重新解析，结果与
  原节点一致（纯函数 + 相同 shared/structure 状态）。

---

## 6. 文件级改动清单（供开发估算，不含实现）

| 文件/模块 | 改动 |
|---|---|
| `server/crates/dsh-core/src/interpolate.rs`（新增） | 模板解析器、节点解析、图/环/深度/限额、`resolve_snapshot`、`validate_snapshot`、错误码、单测 |
| `server/crates/dsh-core/src/model.rs` | `Structure`/`StructureDraft` 增加 `interpolation: bool`（serde default false）；`SharedItem` 不变 |
| `server/crates/dsh-core/src/limits.rs` | 新增模板限额常量 |
| `server/crates/dsh-core/src/command.rs` | `StructureDraftSet` 增加可选 `interpolation`（serde default）；`Display` 不改（只打印变体名） |
| `server/crates/dsh-core/src/validator.rs` | 草稿保存/发布结构调用模板语法/限额；无环校验（环放 interpolate，避免 validator 依赖共享状态） |
| `server/crates/dsh-core/src/state.rs` | `apply_draft_update`：语法检查；`materialize_resolved`：发布候选快照上调用 `validate_snapshot`（需临时 SharedLookup 适配 StateMachine 的 `get_shared`；不解析物化结果，仅校验）；`apply_shared_draft_update/apply_shared_publish` 共享作用域校验；`shared_usage` 扩展扫描模板引用（含草稿或标记）；`apply_publish_structure` 处理 `interpolation` 字段、结构草稿存取 |
| `server/crates/dsh-core/src/lib.rs` | 导出 `interpolate` 模块与类型 |
| `server/crates/dsh-publish/src/lib.rs` | 透传 `interpolation`（结构草稿请求）；Warn 模式 warnings 合并模板校验错误（当前用 `validate_publish` 重算，需改用同一校验函数避免重复路径不一致） |
| `server/crates/dsh-render/src/lib.rs` | 不引入模板逻辑（输入已解析）；可加注释/单测确认 secret 掩码在解析层完成 |
| `server/crates/dsh-api/src/lib.rs` | 新增 `resolve_for_output()` helper（从 state 读快照 + structure + 共享快照 + 构建 `SecretResolver` + access mode）接入 `snapshot`、`render_config`、`admin_config`、`branch_detail`、`branch_diff`、`watch_branch`/`watch_sse`；新增 `draft_preview` handler 与路由；`apply_secret_policy` 与解析层顺序调整（解析层做 secret 替换/标记，`apply_secret_policy` 仅处理仍需掩码的 Secret 值或合并为一步）；结构草稿请求/响应带 `interpolation` |
| `server/crates/dsh-api/src/grpc.rs` | `get_config/get_item` 解析（Masked）并传递 `secret_derived`→`masked`；watch 事件 change 转换（稳定版本解析 masked；gray 标记保留给 SDK 重拉） |
| `server/crates/dsh-api/admin/app.js`（+ `index.html/styles.css`） | 结构页模板开关；草稿页解析预览/错误徽章/明文展示审计提示；版本/diff 展示；共享库引用计数与删除错误展示 |
| `api/openapi.v1.yaml` | Structure/StructureDraft `interpolation`；draft/preview 端点；语义说明 |
| `schema/storage.v1.schema.json` | Structure/StructureDraft 字段；AuditEntry action 枚举（若新增 `draft_preview_reveal`） |
| `sdk/ts/src/index.ts`、`sdk/go/configclient`、`sdk/python/config_client.py` | 契约测试/文档补充（输出已解析、masked 标记、gray 事件重拉）；逻辑多数无需改 |
| `docs/03-structure.md`、`docs/06-shared.md`、`docs/08-curl.md`、`README.md`、`dev_docs/progress.md` | 模板语法/语义/共享 live/secret 掩码/示例/升级开关文档 |
| `scripts/field-interpolation-demo.sh`（新增 e2e）、`scripts/field-interpolation-cluster.sh`（或合并） | 见 §7 |
| `.github/workflows/ci.yml` | e2e job 增加脚本；contracts 自动覆盖 schema/openapi |

**接口/数据形状补充**：

- `draft/preview` 请求：`{ "format": "yaml|json|toml|env"（默认 json）, "reveal": false }`；
  响应：`{ "format": "...", "content": "...", "errors": [{"group","key","code","message"}], "warnings": [...] }`；
  reveal=true 仅管理员会话且写审计 `draft_preview_reveal`；errors 不含值。
- 结构草稿 JSON 新字段 `interpolation`（boolean，缺省 false/旧兼容）；结构发布响应不变。
- 读取端解析错误指标名 `dsh_template_resolve_errors_total{code="ERR_TEMPLATE_*"}`（接入现有 metrics 文本格式）。

---

## 7. 边界规则总表（评审可逐条核对）

| # | 输入/场景 | 规则/结果 | 错误码/状态 |
|---|---|---|---|
| 1 | `interpolation=false`（旧项目/未启用） | 不解析任何 `{}`，输出与现状逐字节一致 | — |
| 2 | `{host}` 同组存在 | 取同组值 | — |
| 3 | `{host}` 跨组唯一 | 取该项目内唯一项 | — |
| 4 | `{host}` 跨组两个同名、无同组项 | 视为歧义 | `ERR_TEMPLATE_AMBIGUOUS_REF` |
| 5 | `{a/host}` | 精确组 a | 不存在 UNKNOWN_REF |
| 6 | `{host}` 同组项与共享同名 | 同组优先；`{shared:host}` 取共享 | — |
| 7 | `{shared:KEY}` 未发布/不存在 | 发布阻断；读取原样兜底 | UNKNOWN_REF |
| 8 | 共享 string 中写 `{host}`/`{g/k}` | 共享作用域错误 | `ERR_TEMPLATE_SHARED_SCOPE` |
| 9 | 跨项目引用（不存在语法） | 不支持；按未知引用处理 | UNKNOWN_REF |
| 10 | `{{literal}}` | 输出 `{literal}` | — |
| 11 | `{{{host}}}` | 输出 `{值}` | — |
| 12 | `{}`、`{ foo }`、`{"a":1}` | 字面量原样（`{` 后非名字起始） | — |
| 13 | `{host` 未闭合 | 保存/发布拒绝；读取原样 | `ERR_TEMPLATE_UNCLOSED` |
| 14 | `{HOST}` 但 key 是 `host` | 大小写敏感 → 未知引用 | UNKNOWN_REF |
| 15 | `int/float/bool/json/array` 被引用 | 转文本（float 最短表示；array 逗号连接；json 原样） | — |
| 16 | `secret` 被引用，Masked | 替换为 `***`，整项 secret_derived=true（gRPC masked=true） | — |
| 17 | `secret` 被引用，Reveal | 解密替换；失败/非 UTF-8 → `***` + warning；审计 config_reveal | 非 UTF-8 不泄漏 |
| 18 | secret 值内含 `{x}` | **不解析**（secret 不是模板） | — |
| 19 | 自引用 `a="{a}"` | 环检测 | `ERR_TEMPLATE_CYCLE` |
| 20 | 多跳环 `a->b->c->a` | 环检测，错误按字典序稳定 | `ERR_TEMPLATE_CYCLE` |
| 21 | 嵌套深度 >16 | 深度错误 | `ERR_TEMPLATE_DEPTH` |
| 22 | 单值引用数 >64 | 限额错误（保存/发布） | `ERR_TEMPLATE_EXPANSION_LIMIT` |
| 23 | 展开结果 >64KB | 限额错误 | `ERR_TEMPLATE_EXPANSION_LIMIT` |
| 24 | 总展开 work >1MB/次 | 中止并记录错误（其余项正常输出） | `ERR_TEMPLATE_EXPANSION_LIMIT` |
| 25 | `array` 空 / 含特殊字符 | `""` / 按 `join(",")` 后由格式渲染器转义 | — |
| 26 | 发布校验失败 Block | 拒绝发布 422 `ERR_PUBLISH_BLOCKED` detail errors | 422 |
| 27 | 发布校验失败 Warn | 发布成功，`warnings` 返回；快照存模板；读取兜底 | 200 + warnings |
| 28 | 旧版本快照含无效引用，读取 | 原样模板兜底 + 指标/日志（无值），不 500 | 200（strict 422） |
| 29 | `{shared:KEY}` 被 SharedDelete 引用 | 拒绝删除（先移除模板引用），错误列位置 | 409/ERR |
| 30 | `{shared:KEY}` 共享发布 Manual 模式 | 无需新分支版本，下一次输出即新值 | — |
| 31 | 共享绑定项（shared=true） | 既有 Auto/Manual 级联/绑定语义不变 | — |
| 32 | 历史版本 `version=N` | 本地引用用 N 值；共享引用仍 live | 文档例外 |
| 33 | 灰度快照 | 本地用灰度快照值；共享 live；gray=true/resolved_version 语义不变 | — |
| 34 | Rollback | 恢复目标快照模板/本地值；不因模板错误阻断回滚；共享 live | — |
| 35 | 备份 dump `admin snapshot` | 原样原始 KV，不解析、不写明文 secret | — |
| 36 | 响应/日志/审计 | 不含 secret 明文、不含展开中间值 | 安全断言 |

---

## 8. 风险与工作量预估

### 8.1 风险

| 风险 | 等级 | 说明与缓解 |
|---|---|---|
| R1 旧数据字面量被误解析 | 中高 | 项目/结构级 opt-in 开关（默认旧项目关）+ `{` 后非名字起始按字面量 + 转义`{{`；文档升级说明；关闭态回归 e2e 锁逐字节一致 |
| R2 共享 live 破坏"历史版本可复现" | 中 | 明确产品取舍并在 UI/文档标注；历史/回滚共享部分跟最新；若产品否决，可改为快照记录 shared version（需快照扩展，留给方案 1/3） |
| R3 secret 经非 secret 字符串泄漏 | 高 | 统一解析层强制传 AccessMode；Masked 替换 `***` + secret_derived 标记 gRPC masked；所有 reveal 入口要求 token/会话 + 审计；错误/日志不含值；e2e 用 grep 全响应/日志断言无明文 |
| R4 混合版本集群 apply 分叉 | 高 | `interpolation` 字段写入结构/命令需全集群升级后启用（升级纪律文档）；apply 只读复制状态、BTree 确定顺序；集群 e2e 断言三节点输出/错误一致 |
| R5 读性能与放大攻击 | 中 | 限额（深度/引用数/输出/work）+ memo 拓扑；锁外解析；必要时只缓存 masked 结果；基准测试与 limit e2e 超时保护 |
| R6 Watch/SDK 契约漂移 | 中 | 稳定版本事件扇出解析 masked；gray 事件沿用"必须重拉 snapshot"契约并补 SDK 契约测试；文档明确 changes 语义 |
| R7 校验规则双实现漂移 | 中 | validate = resolve 同一 parser/graph 实现，仅取值模式不同；单测锁两者错误集合一致；publish warnings 复用统一函数（修掉现在 publish 里重算 validate_publish 的分叉点） |
| R8 共享删除/引用追踪遗漏 | 中 | `shared_usage` 扩展扫描快照+草稿模板；删除守卫 e2e；UI 展示引用位置 |
| R9 读模式 Stale 下 shared live 滞后 | 低中 | 文档说明；Linear 模式可保证；SDK 拉取策略既有；不新增一致性承诺 |

### 8.2 工作量预估（人日，1 人）

| 工作包 | 预估 |
|---|---|
| core：interpolate 模块（解析器+图+限额+单测 ~50 用例） | 3.5–4.5 |
| core/state/command/validator：开关、校验接入、shared_usage、错误码 | 2.5–3.5 |
| api：统一输出解析 helper、snapshot/config/admin/grpc/watch/preview 接入、audit | 2.5–3.5 |
| UI：结构开关、草稿预览/错误/明文、版本展示、共享库提示 | 2–3 |
| SDK/契约/docs/脚本 | 1.5–2 |
| e2e 脚本 + CI + 回归修复 | 2–3 |
| **合计** | **约 14–20 人日**（不含评审与 buffer） |

---

## 9. 设计问题 6：完整 e2e 测试预案

### 9.1 测试分层总览

| 层 | 位置/命令 | 覆盖重点 |
|---|---|---|
| core 单测 | `cd server && cargo test -p dsh-core interpolate` | 语法器边界、转义、命名空间/歧义、类型转换、环/自引用/深度/限额、确定性顺序、secret masked/reveal、共享作用域、validate 与 resolve 错误一致 |
| core 状态机单测 | `cargo test -p dsh-core state_machine`（新增用例） | DraftUpdate 语法拒绝；Publish Block/Warn（环/悬空/歧义/超限）；StructureDraftSet/PublishStructure `interpolation` 开关兼容；Rollback 不阻断；SharedDelete 模板引用守卫；旧日志重放（缺字段默认 false）；无墙钟/解密调用 |
| API 集成测试 | `cargo test -p dsh-api --test http_interpolation`（新增）、`--test grpc_data_plane` | `/snapshot`、`/config` 四格式 masked/reveal + 审计、`/api/v1/.../config`、管理员/数据面 token/PA 越权、gRPC masked+secret_derived、watch changes 解析、draft preview、错误兜底/strict、日志无明文 |
| SDK 契约 | `./scripts/sdk-contract-test.sh`、`./scripts/sdk-grpc-contract-test.sh` 加断言 | TS/Go/Python 拿到已解析值；secret `***`；gRPC masked=true；gray 事件重拉 snapshot 后值正确 |
| 多进程 shell e2e | `./scripts/field-interpolation-demo.sh`（新，dev-single + Manual/Linear 对照）、`./scripts/field-interpolation-cluster.sh`（新，3 节点） | 全链路场景（见 9.2/9.3）、真实二进制、日志/审计/持久化检查、边界/超时 |
| 契约/静态 | `./scripts/check-contracts.sh`、`cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features -- -D warnings` | schema/openapi 同步、格式/告警零容忍 |
| UI（可选/本地） | 新 `scripts/ui-e2e-field-interpolation.js`（沿用 `ui-e2e-*.js` 无头浏览器模式） | 结构开关、草稿原文编辑+解析预览、错误徽章、明文显示审计、共享库引用计数 |

### 9.2 具体 shell e2e 脚本：`scripts/field-interpolation-demo.sh`

**启动**（参考 api-surface-test.sh，带主密钥以验证 secret 路径）：

```bash
#!/usr/bin/env bash
set -euo pipefail
BIN=${BIN:-/home/alex/Projects/Defing/server/target/debug/defing}
PORT=${PORT:-8394}
BASE=${BASE:-http://127.0.0.1:$PORT}
cleanup() { [ -n "${PID:-}" ] && kill $PID 2>/dev/null || true; }
trap cleanup EXIT

head -c 32 /dev/urandom > /tmp/dsh-interp.key
$BIN --dev-single --admin-password admin123 --http-addr 127.0.0.1:$PORT \
  --master-key-file /tmp/dsh-interp.key >/tmp/dsh-interp.log 2>&1 &
PID=$!
for i in $(seq 1 20); do curl -sf $BASE/healthz >/dev/null && break; sleep 0.5; done
curl -sf $BASE/healthz >/dev/null
TOKEN=$(curl -sf -X POST $BASE/api/v1/login -H 'Content-Type: application/json' -d '{"password":"admin123"}' \
  | python3 -c "import json,sys; print(json.load(sys.stdin)['token'])")
AUTH="Authorization: Bearer $TOKEN"
DEV_TOKEN=$(sed -n 's/.*开发数据面 token = \([a-f0-9]*\).*/\1/p' /tmp/dsh-interp.log)
[ -n "$DEV_TOKEN" ]
J()  { curl -sf -H "$AUTH" -H 'Content-Type: application/json' "$@"; }
DP() { curl -sf -H "Authorization: Bearer $DEV_TOKEN" "$@"; }
assert_eq() { [ "$1" = "$2" ] || { echo "FAIL: $3 (got=$1 want=$2)"; exit 1; }; }
jget() { python3 -c "import json,sys; d=json.load(sys.stdin); print(eval(sys.argv[1],{'d':d}))" "$1"; }
```

**场景 1：创建项目 + 启用模板 + 基础展开与多跳（同组/跨组/类型转换）**

```bash
J -X POST $BASE/api/v1/projects -d '{"name":"interp-demo"}' >/dev/null
# 注意：新项目默认 interpolation=true；显式传 true 也幂等
J -X PUT $BASE/api/v1/projects/interp-demo/structure-draft -d '{
 "base_version":1,"interpolation":true,
 "groups":[
  {"name":"app","items":[
    {"key":"host","type":"string","required":true},
    {"key":"port","type":"int"},
    {"key":"secure","type":"bool"},
    {"key":"ratio","type":"float"},
    {"key":"tags","type":"array"},
    {"key":"meta","type":"json"},
    {"key":"path","type":"string"},
    {"key":"url","type":"string"},
    {"key":"full","type":"string"},
    {"key":"raw_json","type":"string"},
    {"key":"escaped","type":"string"},
    {"key":"empty_braces","type":"string"}
  ]},
  {"name":"other","items":[{"key":"suffix","type":"string"}]},
  {"name":"secretgrp","items":[{"key":"pw","type":"secret","secret":true}]}
 ]}' >/dev/null
J -X POST $BASE/api/v1/projects/interp-demo/structure-draft/publish -d '{"comment":"s","request_id":"s1"}' >/dev/null
J -X PUT $BASE/api/v1/projects/interp-demo/branches/dev/draft -d '{
 "updates":[
  {"group":"app","key":"host","value":{"type":"string","str_value":"10.0.0.1"}},
  {"group":"app","key":"port","value":{"type":"int","int_value":6379}},
  {"group":"app","key":"secure","value":{"type":"bool","bool_value":true}},
  {"group":"app","key":"ratio","value":{"type":"float","float_value":1.5}},
  {"group":"app","key":"tags","value":{"type":"array","list_value":["a","b"]}},
  {"group":"app","key":"meta","value":{"type":"json","json_value":"{\"k\":1}"}},
  {"group":"app","key":"path","value":{"type":"string","str_value":"api/v1"}},
  {"group":"app","key":"url","value":{"type":"string","str_value":"http://{host}:{port}/{path}"}},
  {"group":"app","key":"full","value":{"type":"string","str_value":"[{url}]?s={secure}&r={ratio}&t={tags}&o={other/suffix}"}},
  {"group":"app","key":"raw_json","value":{"type":"string","str_value":"{\"a\":1}"}},
  {"group":"app","key":"escaped","value":{"type":"string","str_value":"{{literal}}-{{{host}}}"}},
  {"group":"app","key":"empty_braces","value":{"type":"string","str_value":"{} { not ref }"}},
  {"group":"other","key":"suffix","value":{"type":"string","str_value":"v2"}},
  {"group":"secretgrp","key":"pw","value":{"type":"string","str_value":"s3cret-P@ss"}}
 ]}' >/dev/null
J -X POST $BASE/api/v1/projects/interp-demo/branches/dev/publish -d '{"comment":"v","request_id":"p1"}' >/dev/null

DP $BASE/v1/projects/interp-demo/branches/dev/snapshot > /tmp/snap1.json
assert_eq "$(jget 'd["groups"]["app"]["url"]' < /tmp/snap1.json)" "http://10.0.0.1:6379/api/v1" "url 解析"
assert_eq "$(jget 'd["groups"]["app"]["full"]' < /tmp/snap1.json)" \
  "[http://10.0.0.1:6379/api/v1]?s=true&r=1.5&t=a,b&o=v2" "full 多类型/跨组"
assert_eq "$(jget 'd["groups"]["app"]["raw_json"]' < /tmp/snap1.json)" '{"a":1}' "JSON 样字面量不被解析"
assert_eq "$(jget 'd["groups"]["app"]["escaped"]' < /tmp/snap1.json)" "{literal}-{10.0.0.1}" "转义"
assert_eq "$(jget 'd["groups"]["app"]["empty_braces"]' < /tmp/snap1.json)" "{} { not ref }" "空/空格字面量"
```

**场景 2："最新值"——只改目标项发布，模板项不重发**

```bash
J -X PUT $BASE/api/v1/projects/interp-demo/branches/dev/draft \
  -d '{"updates":[{"group":"app","key":"port","value":{"type":"int","int_value":8080}}]}' >/dev/null
J -X POST $BASE/api/v1/projects/interp-demo/branches/dev/publish -d '{"comment":"port","request_id":"p2"}' >/dev/null
DP $BASE/v1/projects/interp-demo/branches/dev/snapshot > /tmp/snap2.json
assert_eq "$(jget 'd["groups"]["app"]["url"]' < /tmp/snap2.json)" "http://10.0.0.1:8080/api/v1" "目标值更新立即反映"
assert_eq "$(jget 'd["groups"]["app"]["full"]' < /tmp/snap2.json)" \
  "[http://10.0.0.1:8080/api/v1]?s=true&r=1.5&t=a,b&o=v2" "多跳跟随最新"
# 历史版本 v1 仍用旧本地值（共享除外）
DP "$BASE/v1/projects/interp-demo/branches/dev/snapshot?version=2" >/dev/null 2>&1 || true
# 版本号以实际返回为准（结构发布占版本，脚本用 versions 接口取 p1 版本号，这里示意）
```

**场景 3：所有输出口一致性（HTTP 四格式 / 管理面 / gRPC / SSE / 审计 / 无明文泄漏）**

```bash
# 四格式
for fmt in yaml json toml env; do
  DP "$BASE/v1/projects/interp-demo/branches/dev/config?format=$fmt" > /tmp/out.$fmt
done
grep -q '10.0.0.1' /tmp/out.yaml && grep -q '8080' /tmp/out.yaml
grep -q 'http://10.0.0.1:8080/api/v1' /tmp/out.json
grep -q '10.0.0.1' /tmp/out.toml
grep -q 'URL=http://10.0.0.1:8080/api/v1' /tmp/out.env
# 管理面默认 masked（secret 值 ***）
J $BASE/api/v1/projects/interp-demo/branches/dev/config | grep -q '10.0.0.1'
# 数据面 token 默认 reveal /config 返回明文 secret 并审计 config_reveal
DP "$BASE/v1/projects/interp-demo/branches/dev/config?format=json" > /tmp/out.reveal.json
grep -q 's3cret-P@ss' /tmp/out.reveal.json
J "$BASE/api/v1/audit?limit=20" | grep -q 'config_reveal'
# gRPC masked（用 SDK gRPC 测试或 grpcurl；断言 masked=true 且值 ***）
# SSE watch：先订阅，再改 port 发布，断言 changes[].new_value 已解析为 string 且 masked 规则正确
curl -sN -H "Authorization: Bearer $DEV_TOKEN" \
  "$BASE/v1/projects/interp-demo/branches/dev/watch" >/tmp/interp-watch.out &
WPID=$!
sleep 0.5
J -X PUT $BASE/api/v1/projects/interp-demo/branches/dev/draft \
  -d '{"updates":[{"group":"app","key":"host","value":{"type":"string","str_value":"10.0.0.2"}}]}' >/dev/null
J -X POST $BASE/api/v1/projects/interp-demo/branches/dev/publish -d '{"comment":"host","request_id":"p3"}' >/dev/null
sleep 1
kill $WPID 2>/dev/null || true
grep -q '10.0.0.2' /tmp/interp-watch.out
```

**场景 4：secret 引用掩码/明文/防泄漏**

```bash
# 追加模板项 dsn 引用 secret（先改结构再发布）
J -X PUT $BASE/api/v1/projects/interp-demo/structure-draft -d '{
 "base_version":1,"interpolation":true,
 "groups":[ ...原 groups..., 含 {"key":"dsn","type":"string"} ... ]}' >/dev/null
# 实际脚本应读现有结构合并后再 PUT（见实现注意），随后发布结构，草稿写 dsn="pg://{secretgrp/pw}@host/{path}"，发布
# masked 输出：*** 而非明文
DP $BASE/v1/projects/interp-demo/branches/dev/snapshot > /tmp/snap.secret.json
assert_eq "$(jget 'd["groups"]["app"]["dsn"]' < /tmp/snap.secret.json)" "pg://***@host/api/v1" "masked secret 引用"
! grep -q 's3cret-P@ss' /tmp/snap.secret.json
# /config reveal 有明文并审计
DP "$BASE/v1/projects/interp-demo/branches/dev/config?format=json" | grep -q 'pg://s3cret-P@ss@host'
# 管理面无会话 reveal=true → 401；PA 越权 → 403（沿用现有测试）
# 全链路日志/备份 dump 不含明文：
! grep -q 's3cret-P@ss' /tmp/dsh-interp.log
J $BASE/api/v1/admin/snapshot > /tmp/backup.json || true
! grep -q 's3cret-P@ss' /tmp/backup.json
```

**场景 5：共享引用 live（重点对照 `--shared-cascade manual`）**

```bash
# 另起一个服务实例端口 8395：--publish-policy warn --shared-cascade manual --read-mode linear
# 共享库创建 BASE_URL=https://shared.example.com 并发布
J -X POST $BASE/api/v1/shared -d '{"key":"BASE_URL","type":"string","value":{"type":"string","str_value":"https://shared.example.com"}}' >/dev/null
J -X POST $BASE/api/v1/shared/publish -d '{"comment":"v1","request_id":"sh1"}' >/dev/null
# 项目模板 url2="https://{shared:BASE_URL}/{path}"（结构加 string 项），草稿写，发布
# 读 snapshot → https://shared.example.com/api/v1
# 修改共享草稿为 https://new.example.com 并发布（Manual：分支 active_version 不变）
BEFORE=$(J $BASE/api/v1/projects/interp-demo/branches/dev | jget 'd["active_version"]' 2>/dev/null || true)
J -X PUT $BASE/api/v1/shared/BASE_URL -d '{"key":"BASE_URL","type":"string","value":{"type":"string","str_value":"https://new.example.com"}}' >/dev/null
J -X POST $BASE/api/v1/shared/publish -d '{"comment":"v2","request_id":"sh2"}' >/dev/null
DP $BASE/v1/projects/interp-demo/branches/dev/snapshot | jget 'd["groups"]["app"]["url2"]' \
  | grep -q 'https://new.example.com/api/v1'   # ← Manual 下也立即最新（本方案核心断言）
# 共享删除守卫：先删模板引用前，DELETE /api/v1/shared/BASE_URL 必须 409/ERR 且列出引用位置
```

**场景 6：发布拦截与边界（环/自引用/悬空/歧义/未闭合/限额/Warn/开关关闭）**

```bash
# 6a 环 + 自引用：草稿写 a="{b}" b="{a}"，发布应 422 ERR_PUBLISH_BLOCKED，detail.errors 含 ERR_TEMPLATE_CYCLE
CODE=$(curl -s -o /tmp/e.json -w '%{http_code}' -H "$AUTH" -H 'Content-Type: application/json' \
  -X POST $BASE/api/v1/projects/interp-demo/branches/test/publish -d '{"comment":"x","request_id":"e1"}')
# （先为 test 分支写结构和有环草稿；断言 CODE=422 且 grep ERR_TEMPLATE_CYCLE）
# 6b 悬空引用/大小写：{NOPE} / {HOST} → 422 detail ERR_TEMPLATE_UNKNOWN_REF
# 6c 歧义：两组各有 key=host，在第三组模板写 {host} → ERR_TEMPLATE_AMBIGUOUS_REF
# 6d 未闭合 {host → DraftUpdate 400 ERR_VALIDATION（ERR_TEMPLATE_UNCLOSED），不落草稿
# 6e 深度 17 链 / 65 个引用 / 超 64KB 展开 → 422 ERR_TEMPLATE_DEPTH / ERR_TEMPLATE_EXPANSION_LIMIT（脚本用 python 生成 JSON，timeout 10s 防挂死）
# 6f Warn 模式（端口 8395 实例 --publish-policy warn）：同 6a 发布成功 200，响应 warnings 含 ERR_TEMPLATE_CYCLE；
#    读取 snapshot 时出错项原样模板返回、其它项正常，HTTP 200 不 500
# 6g 旧项目开关关闭：新建旧式项目（显式 interpolation=false 或直接以默认旧结构模拟）写 "{host}" 字符串，
#    发布/读取输出原样 "{host}"（逐字节）——锁死兼容回归
# 6h structure publish 打开开关后，旧分支值需重新校验/兜底：断言预览报错、snapshot 原样兜底
```

**场景 7：灰度 / 历史 / 回滚 语义**

```bash
# 灰度发布在 dev 上修改 url 依赖的 host=gray-host（规则 label env=gray），
# 带 X-Dsh-Instance/X-Dsh-Labels: env=gray 的 snapshot 看到 gray-host 与解析后的 url，
# 不带身份看到 stable 的 10.0.0.2；gray=true/resolved_version 断言保持既有契约
# 共享 BASE_URL 更新后：稳定与灰度两端 url2 都是 live 新值（本方案明确语义）
# 灰度 abort 后回落；历史版本读取 url 用历史本地值（旧 port），url2 仍 live
# rollback 到旧版本：新 active 的本地值/模板恢复目标版本，url 随之恢复；shared 仍 live
```

**场景 8：草稿预览 + 错误诊断 + 审计**

```bash
# 草稿（未发布）写 port=9999，POST /api/v1/projects/interp-demo/branches/dev/draft/preview
# 响应 content 中 url 已解析为 9999；errors 为空；reveal=false 无明文 secret
# reveal=true 需管理员会话，响应含明文 secret，审计出现 draft_preview_reveal
# 草稿写入错误（环）时 preview.errors 含 ERR_TEMPLATE_CYCLE（保存阶段只拦语法，跨项环在 preview/publish 暴露）
```

**场景 9：持久化/重启/备份恢复兼容**

```bash
# 重启 dev-single（同 --data-dir/同 key），读取 snapshot 结果一致（快照存模板，读时重算）
# admin snapshot dump 中 url 字段仍是模板字符串 "http://{host}:{port}/{path}"（用 python 检查 dump KV 值），
# 恢复（若脚本支持）后读取仍可重新解析；无迁移步骤
```

### 9.3 集群 e2e：`scripts/field-interpolation-cluster.sh`

复用 `cluster-demo.sh`/`seed-demo.sh` 的三节点启动与 `--bootstrap-peers` 方式：

1. 三节点启动（`--publish-policy block`，可另起 manual 组），leader 建项目/结构（`interpolation=true`）/
   草稿含 `url="{host}:{port}"` 与 `dsn="pg://{secretgrp/pw}@h"`。
2. 发布后分别从 leader 与两个 follower 读 `/snapshot`（数据面 token）：三节点解析结果逐字节
   一致；gRPC 三节点一致且 secret masked。
3. 发布环/悬空模板：三节点都拒绝（422 相同 code/detail），follower 经转发/重定向路径同样；
   `dump_all` 状态哈希/键集合一致（可复用现有 cluster 断言方式）。
4. 共享 Manual publish 后：三节点读取都立即得到新 shared 值（无需新版本）；Linear 读模式在
   follower 返回 leader 重定向契约（复用 g1 既有断言），不产生额外日志/版本。
5. 重启/重放：杀 leader 重启/选新 leader，重启节点 apply 重放校验结果与写入快照一致；
   查询旧版本本地值不随新版本变化、shared 值 live 最新。
6. 故障注入（可选）：解析期间并发发布，读取的 snapshot 是单版本一致视图（锁内取原始快照、
   锁外解析，不存在半新半旧拼接）。

### 9.4 SDK / UI / CI 门禁

- **SDK 契约测试**在现有 `scripts/sdk-contract-test.sh`、`scripts/sdk-grpc-contract-test.sh`
  增加段落：创建模板项 → TS/Go/Python 调 `getSnapshot` 断言解析值；gRPC 断言 masked 与
  `masked=true`；gray watch 事件触发后重拉 snapshot 得到解析值；三种语言输出一致。
- **UI e2e**（可选/夜间）：新 `scripts/ui-e2e-field-interpolation.js` 沿用 `ui-e2e-fill-branch.js`
  的浏览器驱动：结构页开开关保存并发布结构；草稿页输入模板、点解析预览断言只读结果；
  输入错误引用断言错误徽章；打开明文显示断言值且审计新增；共享库页显示模板引用数并阻止删除。
- **CI 门禁（.github/workflows/ci.yml）**：
  - `lint`：fmt / clippy -D warnings（新增模块零告警）。
  - `unit`：`cargo test --workspace` 自动包含 dsh-core 新单测与 API 新集成测试。
  - `contract`：`./scripts/check-contracts.sh` 校验 schema/openapi 新字段与 audit action 枚举。
  - `raft`：现有 raft 测试不退化；集群模板校验用例加入 core/api 测试或新独立测试。
  - `sdk`：两个 SDK 契约脚本新增断言。
  - `e2e`：在 `gray-obs-demo.sh` 后增加
    ```yaml
    - name: field interpolation demo
      env: { BIN: ${{ github.workspace }}/server/target/debug/defing }
      run: ./scripts/field-interpolation-demo.sh
    - name: field interpolation cluster demo
      env: { BIN: ${{ github.workspace }}/server/target/debug/defing }
      run: ./scripts/field-interpolation-cluster.sh
    ```
  - 合并门禁要求：上述全部 job 绿 + e2e 脚本内所有 `assert_eq`/`grep` 失败即非零退出；
    任何"无明文 secret"否定断言失败必须阻断（安全红线）。

### 9.5 断言覆盖矩阵（确保"全部输出入口"都被测到）

| 输出入口 | masked 断言 | reveal 断言 | 解析值断言 | 审计/无泄漏断言 |
|---|---|---|---|---|
| `/v1/.../snapshot` | ✅ | —（该端点恒 masked） | ✅ | 无明文 grep ✅ |
| `/v1/.../config` yaml/json/toml/env | ✅ 无 token/无 reveal | ✅ token/session reveal | ✅ 四格式 | config_reveal ✅ |
| `/api/v1/.../config` | ✅ | ✅ reveal+审计 | ✅ | config_reveal ✅ |
| gRPC GetConfig/GetItem | ✅ masked+secret_derived | —（数据面恒 masked） | ✅ | 无明文 ✅ |
| SSE/gRPC Watch | ✅ changes 解析 | — | ✅ 稳定事件；gray 重拉 ✅ | 无明文 ✅ |
| Admin UI 草稿预览 | ✅ | ✅（审计） | ✅ | draft_preview_reveal ✅ |
| Admin UI 版本/diff 页 | ✅ | — | ✅ | — |
| 草稿编辑响应 | 原文模板（非解析）✅ | — | — | — |
| 备份 `admin snapshot` | 原始模板/密文 ✅ | — | 不解析 ✅ | 无明文 ✅ |
| SDK TS/Go/Python | ✅ | — | ✅ | — |

---

## 10. 评审需要拍板的开放点（供 oracle 交叉评审）

1. **共享 live 的边界**：是否接受 `{shared:KEY}` 在历史版本/回滚中仍跟随最新？
   （本方案接受；若否决，需改为快照记录 shared version 快照引用，成本上升并接近方案 3。）
2. **`{name}` 裸名多候选**：本方案报歧义还是规定"同组优先、跨组需 `{g/k}`、跨组同名直接歧义"。
   （已定：同组命中优先；跨组多候选报 AMBIGUOUS；如希望跨组必须显式限定，可收紧为报错。）
3. **float 格式化细节**：默认 `serde_json` 最短表示（`2.0` 保留 .0）需与 SDK/测试锁定；
   若产品不关心可简化为 Rust `f64::to_string`（`2`）。
4. **array 引用转换**：`join(",")` 是否够用；是否本轮不支持 array 引用（报错）更安全。
5. **开关范围**：结构级 `interpolation`（本方案） vs 节点全局开关（会导致 apply 分叉，不可取）；
   新项目默认 true 是否符合预期。
6. **Watch changes 解析**：稳定事件在 API 扇出解析 masked 需要 build snapshot 的开销；
   若希望事件始终只做"失效信号"，可保持 changes 原文并在 SDK 契约强制重拉（见 R6）。
