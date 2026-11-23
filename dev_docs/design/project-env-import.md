# 设计文档：新建项目支持「从 .env 文件导入结构与值」（project-env-import）

状态: v3（已实现并通过实现后复核；P0/P1/P2 findings 已修）
日期: 2026-11-18
范围: 服务端（`dsh-core` 纯解析器 + 状态机命令，`dsh-api` handler/路由）+ Admin UI（`server/crates/dsh-api/admin/` 三文件）+ `dsh-render` env 引号修正 + openapi/存储 schema 枚举 + 教程 docs/02-project.md
关联文档: docs/02-project.md §2.1（新建项目 / 克隆结构）、dev_docs/design/project-clone.md（同入口的克隆设计）、dev_docs/aegis/plans/2026-11-18-project-env-import.md（开发计划）

---

## 1. 背景与问题

### 1.1 现状

「配置管理」页「新建项目」弹窗（`actions.newProjectModal`，admin/app.js:434）目前只支持：

1. 输入项目名 → 创建空结构项目（`apply_project_create`，dsh-core/state.rs:1395，结构 v1 + dev/test/prod 三分支，`active_version=0`）；
2. 可选「从现有项目克隆结构」（`clone_from`，设计 project-clone）。

两者都不能把一份**已经存在的运行环境配置**（典型：部署目录里的 `api.env`）快速变成 Defing 里的项目。实际痛点：

- 从传统 `.env` 部署迁移到 Defing：几十个键要逐个在结构页手工建项、再到三个分支逐个填值；
- **误删除恢复**：项目被删后，结构、三分支值全部丢失；服务器上/镜像里通常还留着当时部署的 `.env`，但无法直接回灌；
- 结构页/草稿页三次重复劳动（结构 + dev + test + prod），且容易漏键。

### 1.2 目标（用户原话拆解）

> 在新建项目的时候，可以通过上传一个 .env 的文件，比如 api.env。然后通过解析文件结构，自动创建结构和三个分枝的值（先都取一样的，可以后续手动改嘛）。也方便误删除后可以通过已经部署的 .env 文件来恢复设置。

- 新建项目弹窗内可**可选**上传一个 `.env` 文本文件；
- 解析 `KEY=VALUE` 行，自动创建**结构**（分组 + 配置项）和 **dev/test/prod 三个分支的值**（三支初始相同）；
- 导入后仍走既有「草稿 → 发布 → 通知」闭环，值可随时手动改；
- 项目被误删后，用同一份 `.env` 重建同名项目即可恢复键与值（恢复语义见 §3 D10）。

### 1.3 明确不做（本期）

| # | 不做 | 理由 |
| --- | --- | --- |
| N1 | 不做 `.env` 元数据/分组/类型/secret 的完整还原 | `.env` 是扁平、无类型的字符串格式；要精确还原需改导出格式（元数据注释），属于独立设计（见 D3/D10） |
| N2 | 不支持导入到**已存在**的项目（只能随新建项目导入） | 用户诉求是「新建项目时上传」+「误删后重建」；导入已有项目涉及合并/覆盖策略，另行设计 |
| N3 | 不自动识别/加密 secret | 键名启发式误判（如 `SORT_KEY`）会把值变成 SDK 掩码，直接破坏部署；secret 需要主密钥，dev/恢复场景不一定具备。保持保守：全部 string 明文 |
| N4 | 不做类型推断（int/bool/float） | `.env` 无类型；推断会静默改写值（`VERSION=1.10`→1.1、`ZIP=01234`→1234），破坏「恢复」保真。全部 string，后续在结构页按需调整 |
| N5 | 不改权限矩阵 | 新建项目仍仅超级管理员（PA/GA 无创建权限），导入端点沿用并在 handler 加防御 |
| N6 | 不恢复 PA 账号、访问令牌、审计、灰度 | 这些资源不属于 `.env`；误删历史问题的孤儿账号清理见 docs/02-project.md 提示 |
| N7 | 不改数据面 / SDK / proto / 存储实体 | 导入产物是普通项目，全部走既有读写路径；仅补存储 schema 中 `AuditEntry.action` 的枚举值 |
| N8 | 不新增「预览」接口 | 导入结果由文件唯一确定；失败一次性返回行级错误，不产生半成品；失败时弹窗保持打开可重试 |

---

## 2. 设计前检查

```text
Existence Check:
- Proposed new surface: `Command::ProjectImportEnv` + `POST /api/v1/project-imports/env` + core 解析器
- Existing owner / reuse candidate: `Command::ProjectCreate`（clone_from 扩展先例）、`apply_publish`、结构/草稿既有存储
- Why existing surface is insufficient:
  1) 单条 ProjectCreate 目前只落结构、不落值、不发布；把 env 载荷塞进 ProjectCreate 会让旧节点忽略未知字段后**静默创建空项目**（serde 默认忽略未知字段，滚动升级期副本分歧风险）；
  2) 多步 API 编排（建项目→结构草稿→发布→三支草稿→三支发布，共 9 次写）在任一步失败会留下半成品，与「误删恢复」的可靠性诉求冲突。
- Creation proof: 新命令把「项目 + 结构 v1 + 三支草稿 + 三支 v1 发布」收敛为**一次 Raft 写**；失败整体回滚。复用 apply_publish，不复制发布/版本/事件逻辑。
- Entropy / retirement impact: 无新增持久化实体；无第二套发布实现；解析器是纯函数、单一职责；后续若做「导入已有项目」可复用解析器与 payload 校验。
- Decision: add-with-proof
```

```text
Product Risk Lens:
- Value: 把「几十个键 × 4 处」的手工录入压成一次上传；误删后可由部署现场文件恢复。
- Non-goals: 不做类型/secret/分组元数据还原；不做导入已有项目（§1.3）。
- Trade-offs: 牺牲类型保真换「值零失真」；服务端原子导入换实现量（一个新命令 + 解析器 + 一个 renderer 引号修正）。
- Decision needed: 是否接受「全部 string、默认组 default、三支自动发布 v1」三项默认（§3 D3/D4/D10）。
```

```text
Architecture Integrity Lens:
- Invariant: 结构项目级强一致；值分支级独立；发布只能经既有发布路径产生版本/事件。
- Canonical owner / contract: 结构约束仍由 dsh-core validator 唯一裁决；发布仍由 apply_publish 唯一实现；解析只在 API 层发生一次。
- Responsibility overlap: 无（ProjectCreate 与 ProjectImportEnv 是互斥用例；项目创建校验/落库抽共享 helper，不复制规则）。
- Higher-level simplification: 「解析结果 + 目标项目」作为命令载荷，apply 只做持久化与发布，不解析原文——确定性/重放友好。
- Retirement / falsifier: 若后续导出端能携带结构元数据，本设计的 string/默认组约定可被精确还原替换；解析器接口不变。
- Verdict: 方向成立，采用「新命令 + API 层解析 + 命令内复用 apply_publish」。
```

---

## 3. 设计决策

| # | 决策点 | 结论 | 理由 |
| --- | --- | --- | --- |
| D1 | 入口 | 「新建项目」弹窗内增加可选文件选择；**与克隆结构互斥**：选文件 → 清空克隆下拉；选克隆 → 清空文件；不清空时以文件优先（正常交互不会两者同时有值） | 一个入口覆盖「空建 / 克隆 / .env 导入」三种建项目方式；互斥避免语义冲突（克隆结构的类型与 `.env` 字符串值可能不匹配）。不用 `disabled`（文件选择器取消/重开时易残留禁用态） |
| D2 | 解析位置 | 服务端 `dsh-api` handler 调用 `dsh-core` 的**纯解析函数**；命令只携带解析结果（`groups` + `values`） | 解析策略不进入 apply，Raft 重放确定性不受未来解析规则变化影响；CLI/SDK 未来可复用同一解析器 |
| D3 | `.env` → 结构映射 | 单组 `default`；每个键一个 item：`type=string`、`required=false`、`secret=false`、无 `validate/description/shared`；key 保留原始大小写与全名（不拆前缀） | `.env` 无分组/类型信息；保留全名/大小写才能匹配部署环境变量名；拆前缀或转大写会改 key，可能让构建脚本回读的 env 与部署文件不一致 |
| D4 | 三支初值 | dev/test/prod 写入**相同值**，并在同一条命令内各自**发布 v1**（版本 comment `从 .env 导入`） | 「恢复设置」必须立即可用（`/snapshot`、`/config`、SDK 读的是活动版本，而不是草稿）；也符合用户「先都取一样的」 |
| D5 | 原子性 | 新增单个 `Command::ProjectImportEnv`：项目、结构 v1、三支草稿、三支 v1 版本在一次 apply 内完成；任一校验/发布失败 → `pending_ops` 整体 abort，项目不会残留 | apply 既有语义「命令失败无部分生效」；误删恢复不能留下半成品 |
| D6 | 命令形态 | **新增** `ProjectImportEnv`，不扩 `ProjectCreate` 字段 | 旧节点对新增字段会静默忽略（serde 未知字段）→ 滚动升级期可能创建空项目、状态分歧；新增变体在旧节点上解码失败（安全失败）。且导入载荷大、需发布，不该污染普通创建 |
| D7 | API | `POST /api/v1/project-imports/env`（**不在** `/projects/{p}` 命名空间内），仅超级管理员；请求 `{name, env_content, env_filename?}`；响应 `{id, branches, imported_items, warnings, warning_count}`；解析/限额失败 422 `ERR_VALIDATION`，`detail.errors[] = {line, message}` | 避开「项目名叫 import-env」导致的 PA 授权绕过与 `/projects/{p}` 静态段遮蔽（复核 P0/P1）；handler 内再加 `is_super` 防御。409 = 项目已存在（重试语义见 §4.4） |
| D8 | 解析规则 | 见 §4.1（UTF-8/BOM、引号内保留 CR/LF、注释、export、单双引号、跨行双引号、无插值、`#` 字面量、重复键后者覆盖+告警、严格行级错误、错误上限即停） | 覆盖 shell/dotenv/Docker 常见写法；对「值保真」优先（不剥内联注释）；错误严格（不静默丢键）；扫描有界（防病态输入） |
| D9 | 限额与错误码 | 文件 ≤256KiB；key ≤128B 且 `[A-Za-z0-9._-]`；单项**解码后**值 ≤64KiB；项数 ≤10000（解析期即拒绝）；最多 50 条行错误；**解析期限额均用 `ErrorKind::Validation`（422）**；apply 侧既有 `MAX_PROJECTS` 仍沿用 `LimitExceeded`（429，项目总数上限，属既有语义，不在本期改） | 复用既有常量；256KiB 保证 JSON body（含转义）在 axum 默认 2MB 内；解析期拒绝避免把超限载荷写进 Raft；错误码与文档/UI/测试一致 |
| D10 | 恢复语义 | **env 级保真**：键名（含大小写）与值精确保留（引号内 CR/LF 也保留）；分组/类型/required/secret/共享**不随 `.env` 传播**，导入后统一 string + default 组。已脱敏导出（`***`）会被当作字面值导入；小写键在 Defing 导出时会被既有 renderer 转大写；`foo` 与 `FOO` 并存时导出会撞成两行 `FOO=`，再导入会合并成 1 项（导入时给 warning，不拒绝）。重建同名项目前须确认旧孤儿 PA/令牌已清理（历史误删缺陷的升级纪律） | 诚实定义能力边界；完整还原需要元数据格式（N1） |
| D11 | 审计 | 新增 action `project_import_env`，detail 记 `{items, branches, filename, warning_count}`，**不记任何值**；存储 schema 的 `AuditEntry.action` 枚举补该值 | 可追溯「谁从哪个文件导入了多少项」，不把明文再抄进审计；枚举是封闭的，必须同步 |
| D12 | UI 成功/失败行为 | 成功后选中新项目、切到「结构」页签、toast「从 {file} 导入 N 项（{branches} 已发布 v1）」；失败时**弹窗保持打开**，在弹窗内显示行级错误，保留项目名与已选文件（可重选文件后重试）；重复项目 409 给出「请先删除同名项目」 | 主失败路径（修 `.env` 后重试）不用重开弹窗、重填项目名 |
| D13 | 草稿页多行值 | `type=string` 且当前值含 `\n`/`\r` 时，草稿页用 `<textarea rows=3>` 渲染（保存/填充逻辑不变） | 导入的 PEM/证书/多行值若用 `<input>` 渲染，任一无关「保存草稿」都会把换行压平；不修则恢复场景有静默数据损坏 |
| D14 | env 导出引号修正（`dsh-render`） | `env_value` 的加引号条件补 `'`、`\t`、以及首尾空白（`s.trim()!=s`）；仍用双引号 + 反斜杠/引号转义 | 现有导出对 `'hero'`、纯制表符、首尾空白不引号，导入会去引号/trim，导致 `导出→导入` 不保真；这是本特性的直接依赖（复核 P1） |
| D15 | 草稿保存空值判定 | `saveDraft` 由「`!raw.trim()` → 视为清空/删除」改为「`raw === ''` 才算清空」；纯空白/纯换行的 string 值按值保存 | D13 的 textarea 与 D14 的引号会让「纯空白值」变得可达；原逻辑会在任一无关保存时把它静默删掉。只改空判定，不改变 secret/checkbox 分支 |

---

## 4. 服务端设计

### 4.1 解析器（新增 `server/crates/dsh-core/src/env_import.rs`）

纯函数、无 IO、无墙钟。公开接口：

```rust
pub const ENV_GROUP: &str = "default";
pub const MAX_ENV_BYTES: usize = 256 * 1024;
pub const MAX_ENV_ERRORS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvIssue {
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedEnv {
    /// 恒为单组 `default`；item 顺序 = 键首次出现顺序
    pub groups: Vec<GroupDef>,
    /// group → key → Value::String
    pub values: BTreeMap<String, BTreeMap<String, crate::model::Value>>,
    pub item_count: usize,
    /// 不影响导入的提示（当前仅重复键覆盖；最多 50 条）
    pub warnings: Vec<EnvIssue>,
    /// 重复键告警总数（可能 > warnings.len()）
    pub warning_count: usize,
}

/// 解析失败：ErrorKind::Validation，message 为摘要（最多 3 条行错误 + 总数），
/// detail = {"errors":[{line,message}...], "warnings":[...]}。
pub fn parse_env(content: &str) -> Result<ParsedEnv, Error>;

/// apply 侧防御：groups 非空、结构合法、每个 item 非 shared/string、values 恰好覆盖。
pub fn validate_import_payload(
    groups: &[GroupDef],
    values: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Vec<String>;
```

解析流程：

1. **规模**：`content.len() > MAX_ENV_BYTES` → 422（`Error::validation`，不按行）。
2. **编码/前缀**：入参已是 `String`（JSON 保证 UTF-8）；去掉开头一个 U+FEFF。
3. **逐逻辑行扫描**（字符级状态机）：
   - **换行只在引号外作为行终止符**：`\r\n` 消费两个字符、行号 +1；单独 `\r` 或 `\n` 行号 +1；**引号内的 `\r`/`\n` 原样保留**（Defing 导出多行值用字面换行，CR 值用双引号包裹且不转义）。引号内：`\n` 行号 +1；`\r\n` 保留两字符、仅按 `\n` 计一次；单独 `\r` 行号 +1；反斜杠后跟字面 LF/CR（未知转义）同样计数，值保留 `\` + 换行两字符。所有后续行错误/重复键行号都基于该计数（CRLF 文件与多行值后的行号均不偏移）。
   - 行首允许 ASCII 空格/Tab；纯空白行跳过；首个非空白字符 `#` 的整行注释跳过。key/未加引号值的两端 trim 使用 ASCII 空格/Tab（`export` 前缀同）；引号内内容不做 trim（含 NBSP 等 Unicode 空白时由 renderer 加引号、解析器原样保留）。
   - 可选 `export` 前缀：`^[ \t]*export[ \t]+`；`export=1` 是键 `export`，`export export=1` 是键 `export` 值 `1`。
   - 取**第一个** `=` 切分（引号外）；没有 `=` → 行错误 `缺少 '='`。
   - key = 左侧 `trim()`；用 `validator::valid_key_name` 校验（非空、≤128B、字符集 `[A-Za-z0-9._-]`），失败 → 行错误。错误文案回显键名时**截断到 64 字符并剔除控制字符/`<>&"'`**；错误/告警**不得回显值或整行内容**（防把密码抄进审计/UI）。
   - value 右侧：先 `trim_start()` 再判断引号（`KEY = "v"` 得到 `v`，不是字面 `"v"`）：
     - 以 `'` 开头：扫描到下一个 `'`，内容原样（可跨行；`\` 不转义）；闭合后允许空白，或空白后接 `#` 注释（忽略到行尾），否则行错误；
     - 以 `"` 开头：扫描到未转义的 `"`（可跨行）；转义 `\\`→`\`、`\"`→`"`、`\n`→换行、`\r`→CR、`\t`→TAB；其余 `\x` 原样保留（反斜杠+字符）；闭合后允许空白或空白后 `#` 注释，否则行错误；
     - 否则：未加引号值 = 右侧 `trim()`；**不剥内联注释**（`#` 及其后全部是值的一部分），与 `source`/Docker env_file 语义一致，避免密码/URL 被截断。
   - 未闭合引号 → 在值起始行报 `引号未闭合`，**并终止扫描**（无法可靠重同步，避免病态输入反复重扫到 EOF）。
   - 值按**解码后** UTF-8 字节计，> `MAX_VALUE_BYTES`（64KiB）→ 行错误。
   - 空值（`KEY=`、`KEY=""`）合法，存空字符串。
   - 错误达到 `MAX_ENV_ERRORS` → **停止扫描**，汇总为「≥50 处」（UI/文案用「≥」）。
4. **插值**：不做 `$VAR`/`${VAR}` 展开，字面保留（与 Defing env 导出一致）。
5. **重复键**：后值覆盖前值（保持键首次出现位置），warning：`第 N 行：重复键 X（首次出现于第 M 行），已采用后值`；`warning_count` 累计，`warnings` 最多 50 条。另做**大小写撞名提示**：若 `X.to_uppercase()` 与先前键相同但键名不同（如 `foo`/`FOO`），追加 warning「键大小写冲突：`foo`/`FOO`，Defing env 导出会合并为一行，重新导入将少 1 项」（不拒绝，真实 .env 存在 `Path`/`PATH` 类场景）。
6. **项数**：唯一键数 > `MAX_ITEMS_PER_PROJECT`（10000）→ 立即终止扫描并 422 `env 项数超过上限 10000`（**项数超限优先于已收集的行错误**；解析期即拒绝，命令不进入 Raft）。
7. **结果**：若有行错误 → 汇总 422（detail 同时带 warnings）；若无任何键 → 422 `env 文件中没有可导入的键值对`。
8. **结构构造**：`GroupDef { name: "default", items: [ItemDef { key, ty: String, required:false, secret:false, validate:None, description:None, shared:false }] }`；`values["default"][key] = Value::String(value)`。

> 与 Defing 导出的兼容性：`dsh-render` 的 env 输出为 `KEY=VALUE`、**键统一转大写**、无组前缀。**对全大写键**（.env 惯例 / Defing 导出），本解析器 + D14 的引号修正使 `导出 → 导入 → 再导出` 在键/值文本上稳定（键序、引号策略可能不同；类型/secret 不保真）。导入**保留键的原始大小写**，小写键在导出时被既有 renderer 转大写，属既有导出行为；`foo` 与 `FOO` 同时存在时导出会撞名，导入端不额外改写（文档提示）。

### 4.2 命令（`server/crates/dsh-core/src/command.rs`）

```rust
/// 新建项目并原子导入 .env 解析结果：结构 v1 + dev/test/prod 相同值 + 三支各发布 v1。
ProjectImportEnv {
    name: String,
    groups: Vec<GroupDef>,
    /// group → key → value（三个默认分支共用；apply 校验与 groups 一致）
    values: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    operator: String,
    #[serde(default)]
    ts: i64,
},
```

- 不修改 `ProjectCreate`；旧日志/旧客户端零影响。
- 载荷是解析结果而非原文：解析规则演进不会改变历史日志的 apply 结果。
- 本命令路径**只做 put、不做 delete**：`flush_pending` 的「先删后插」批内顺序不会影响本命令（seed 草稿 → publish 清空草稿均为同 key put，后写覆盖）。

### 4.3 状态机（`server/crates/dsh-core/src/state.rs`）

`apply_inner` 新增分支；新增 `apply_project_import_env`，并抽出与 `apply_project_create` 共享的创建 helper，避免两套校验/落库逻辑漂移：

```text
共享 helper：
- ensure_new_project(&self, name) -> Result<ProjectId, Error>
    valid_name / MAX_PROJECTS / 重名冲突（与普通创建完全一致）
- write_project_base(&mut self, id, name, now_ms, groups) -> Result<(), Error>
    Project + idx/pname + Structure{version:1, groups}

apply_project_import_env：
1. id = ensure_new_project(name)
2. validate_import_payload(groups, values) 非空 → 返回 validation（纯防御；handler 已解析）
3. comment 缺省「从 .env 导入」；> MAX_COMMENT_BYTES → validation
4. write_project_base(id, name, now_ms, groups)
5. 对 [dev, test, prod]：
   a. BranchState::new(1)；value_draft = values（DraftValue{updated_at: now_ms}）；draft_rev = 1；save_pending
   b. events.extend(self.apply_publish(id, branch, comment, "env-import:{name}:{branch}", now_ms, operator, Block)?)
6. Ok(events)
```

- **复用发布**：`apply_publish` 负责完整性校验、物化、v1 Full 快照、版本记录、清空草稿、`ValuePublish` 事件；不复制发布逻辑。
- **原子回滚**：任一步 `Err` → `apply` 清空 `pending_ops`，项目/结构/分支/版本全部不落盘（state.rs `apply` 现有语义）。
- **确定性**：只读命令载荷与 Raft 状态；`now_ms` 由 API 注入；无 IO/日志/墙钟。
- **限额错误码**：解析器/API 的限额一律 `Error::validation`（422）；apply 侧 `validate_structure` 的 `MAX_ITEMS` 只在防御性 payload 校验失败时触发，正常路径解析器已先拒绝。

### 4.4 API（`server/crates/dsh-api/src/lib.rs`）

路由（**独立命名空间**，不与 `/api/v1/projects/{p}` 冲突）：

```rust
.route("/api/v1/project-imports/env", post(import_project_env))
```

Handler 首行防御：

```rust
if !is_super(&principal.0) {
    return Err(ApiError(dsh_core::Error::new(
        dsh_core::ErrorKind::Forbidden,
        "仅超级管理员可导入项目",
    )).into());
}
```

（`authorize` 对该路径默认拒绝 GA/PA；handler 防御防止未来矩阵改动引入绕过。）

请求/响应：

```jsonc
// POST /api/v1/project-imports/env
{
  "name": "api",
  "env_content": "REDIS_HOST=10.0.0.1\nPORT=6379\n",
  "env_filename": "api.env"      // 可选，仅用于版本 comment/审计；去控制字符、截断 100 字符
}
// 200
{
  "id": "api",
  "branches": ["dev", "test", "prod"],
  "imported_items": 2,
  "warnings": [{ "line": 9, "message": "重复键 PORT（首次出现于第 3 行），已采用后值" }],
  "warning_count": 1
}
// 422 ERR_VALIDATION（解析/限额/非法项目名）
{
  "code": "ERR_VALIDATION",
  "message": "env 解析失败：第 3 行 非法键名 \"MY KEY\"；第 7 行 引号未闭合（共 2 处；达到上限时显示 ≥50 处）",
  "detail": {
    "errors": [{ "line": 3, "message": "..." }, { "line": 7, "message": "..." }],
    "warnings": []
  }
}
// 409 ERR_CONFLICT：同名项目已存在（建项目非幂等；客户端重试不会静默成功）
```

Handler 流程：

```text
1. is_super 防御
2. env_content 字节 ≤ MAX_ENV_BYTES（Validation/422）
3. parse_env(&env_content)?                      // 422 + detail
4. filename 清洗（去控制字符、trim、截断 100 字符）；comment = 「从 .env 导入（{file}）」/「从 .env 导入」
5. app.write(Command::ProjectImportEnv { name, groups, values, comment, operator, ts })
6. audit "project_import_env" { items, branches:["dev","test","prod"], filename, warning_count }（无值）
7. 200 响应（含 warnings / warning_count）
```

权限：`authorize` 对超级管理员恒放行；GA/PA 对该路径默认拒绝（GA 仅项目 GET，PA 白名单不含），handler `is_super` 二次防御。`env_filename` 只进 comment/audit，不进 key/结构。

边界：请求体超过 axum 默认 2MB 时由框架返回 413（非 `ApiErrorBody`），本端点正常上限 256KiB + JSON 转义 < 2MB；文档注明 413 为框架行为。

### 4.5 契约与 schema

- `api/openapi.v1.yaml`：新增 path（请求/响应/422/409），`warnings` 明确为 `[{line,message}]`（与其它端点的 `warnings: [string]` 形状不同，文档写清）；`env_content` 标注 maxLength 262144（**字节**，OpenAPI 的 maxLength 是码点，描述里写清服务端按 UTF-8 字节校验）；`POST /projects` 描述加一句「从 .env 导入见 `/project-imports/env`」。
- `schema/storage.v1.schema.json`：`AuditEntry.action` 封闭枚举新增 `project_import_env`（**不是零改动**；`check-contracts.sh` 只查 $defs 存在性，需手工保证）。
- `proto/`、数据面、SDK、`dsh-storage` 结构不变。

### 4.6 `dsh-render` env 引号修正（D14）

`env_value` 的字符串加引号条件从「空 / 含空格、`#`、`"`、`\`、`\n`、`\r`」扩为：

```rust
s.is_empty()
  || s.trim() != s
  || s.contains([' ', '#', '"', '\'', '\\', '\n', '\r', '\t'])
```

仍用双引号 + `\\`/`\"` 转义，值内字面量不转义（换行/制表符保持字面）。新增单测：`'hero'`、`'`、`\t`、` a `、`a\tb` 的导出→解析回读一致。

---

## 5. Admin UI 设计

### 5.1 通用弹窗扩展：file 字段 +「锁定提交」

`index.html` 在 `#modal-select-field` 后追加：

```html
<div class="field hidden" id="modal-file-field">
  <label for="modal-file" id="modal-file-label"></label>
  <input class="in" id="modal-file" type="file" accept=".env,text/plain">
  <div class="hint" id="modal-file-hint"></div>
</div>
<div class="field-err hidden" id="modal-err"></div>
```

`j()` 增加 `e.detail = body.detail`（仅附加字段；既有错误处理不变），供行级错误展示。

`openModal(o)` 增加 `o.file = { label, hint, accept }` 与 `o.lockOnOk` 支持：

- 每次打开：显示/隐藏 file 字段、设置 label/hint/accept、**清空 `#modal-file.value`**、`#modal-select.disabled = false`、清空 `#modal-err`；
- `modal-ok` 回调参数：select 或 file 可见时返回 `{ value, select, file }`；否则仍返回字符串（既有调用方不变）；
- `lockOnOk = true` 时：先不关闭弹窗，`await cb(param)`；返回非 `false` 才 `closeModal(true)`；抛错/返回 `false` 时把错误写进 `#modal-err` 并保持打开（提交期间按钮 busy/disabled）；
- 未设置 `lockOnOk` 的既有弹窗行为完全不变。

### 5.2 新建项目弹窗（`actions.newProjectModal`）

```text
openModal({
  title: '新建项目',
  input: true, label: '项目名', ...,
  select: 现有克隆下拉（不变）,
  file: {
    label: '从 .env 导入结构与值（可选）',
    hint: '仅支持 KEY=VALUE 文本；键原样导入 default 组、全部为 string、值三支相同并发布 v1；值按明文存储；选择文件后不使用克隆',
    accept: '.env,text/plain',
  },
  lockOnOk: true,
  onOk: ...
})
```

交互约束（file 存在时）：

- file 选中非空 → 克隆下拉 `value=''`（不 disable），hint 追加「已选择 {name}（将忽略克隆）」；
- 克隆下拉选中非空 → 清空 file 输入；
- 每次重开弹窗由 `openModal` 重置两者，不存在禁用态残留；
- 提交时 file 优先（正常状态不会两者同时有值）。

`onOk` 流程（`lockOnOk` 下**所有失败都抛错**，由 modal-ok 捕获写入 `#modal-err`；不在此回调内 `toast(err)` 吞掉错误）：

```text
name = r.value.trim(); file = r.file; cloneFrom = r.select
1. name 为空 → 抛错「请输入项目名」（弹窗保持打开）
2. file 存在：
   a. file.size > 256*1024 → 抛错「.env 文件不能超过 256KiB」
   b. buf = await file.arrayBuffer()；TextDecoder('utf-8',{fatal:true}).decode(buf)
      读/解码失败 → 抛错「无法读取所选文件或文件不是有效 UTF-8，请重新选择」
   c. POST /api/v1/project-imports/env { name, env_content, env_filename: file.name }
   d. 成功：S.project = resp.id；S.branch = ''；S.pubStruct = null；await loadProjects()；
      setPane('structure')；toast「项目已创建：从 {file.name} 导入 {imported_items} 项（{branches.join('/')} 已发布 v1）」
      warnings/warning_count 非空 → warn toast「{warning_count} 条告警：重复键以后者为准」
3. 无 file：沿用现有逻辑（普通创建 / clone_from）
4. catch(e)：
   - 422 且有 detail.errors → 拼「第 N 行 …；…（共 M 处，仅列前 5 条；上限时 ≥50）」用 **textContent** 写入 #modal-err（弹窗保持打开，禁止 innerHTML）
   - 409 → 「项目已存在：导入仅支持新建，请先删除同名项目」
   - 其他 → e.message
```

### 5.3 草稿页多行 string（D13）

`draftStructRowHtml` 的 `string` 分支：若 `val.str_value` 含 `\n`/`\r`，渲染

```html
<textarea class="in mono draft-in" rows="3" data-text-key="g/k" data-ty="string" spellcheck="false"></textarea>
```

否则保持 `<input>`。**内容不写进 HTML 字符串**：HTML 解析会丢掉紧跟 `<textarea>` 的首个 LF、并把 CR/CRLF 归一化；渲染后由 JS 从 `S.draftText['g/k']` 赋 `ta.value`（json textarea 同法），保证首字符 LF / 引号内 CR 原样。`saveDraft` 的 `.draft-in` 收集逻辑对 textarea 透明（`inp.value`）；fill-from-branch 的 `applyFillToControl` 同样直接写 `.value`，无需改。

同时修正空值判定（D15）：`saveDraft` 中仅 `raw === ''` 视为「清空/删除草稿」；`raw === '   '`/`'\n'` 等纯空白值按值保存（否则无关保存会把多行值的尾部/纯空白值静默删掉）。新增 e2e：导入含多行值/纯空白值的项目 → 无关项「保存草稿」→ 再读 `/config`，值未被压平/删除。

### 5.4 样式

- `#modal-file { padding: 5px 8px; }`；`#modal-file::file-selector-button` 用既有按钮 token 配色（暗色主题下不刺眼）；
- `#modal-err` 复用 `.field-err`（红色、可换行）；
- 超长文件名输入框内截断显示（`text-overflow` 由浏览器处理，不额外造组件）。

---

## 6. 兼容性边界

| 面 | 保证 |
| --- | --- |
| 旧客户端 / 旧日志 | `ProjectCreate` 不变；新命令只由新端点产生；旧日志无该变体，重放不受影响 |
| 滚动升级 | 旧节点遇到新命令变体解码失败（显式失败），不会静默创建空项目；升级窗口内不调用新端点 |
| 路由 | 新端点在 `/api/v1/project-imports/env`，不与任何项目名冲突；项目名 `import-env` 仍可正常 GET/DELETE |
| 权限矩阵 | 新端点仅超级管理员（矩阵默认拒绝 + handler `is_super` 防御）；GA/PA 行为不变 |
| openapi | 仅新增 path；既有端点请求/响应不变 |
| 存储 schema | 仅 `AuditEntry.action` 枚举补值，无实体/字段变更 |
| 既有 UI 弹窗 | `openModal` 新增可选 file/lockOnOk；未使用这两个选项的弹窗回调仍为字符串、行为不变 |
| 草稿页 | 仅「含换行/回车的 string 值」改为 textarea；其它类型/单行 string 不变 |
| 数据面 / SDK / proto | 零改动；导入结果是普通项目，读取路径完全复用 |
| 限额 | 解析期 ≤256KiB/≤64KiB 值/≤10000 项；错误统一 422；≤50 条行错误 |

---

## 7. 测试计划

| 层 | 用例 | 位置 |
| --- | --- | --- |
| 解析单测 | 基本 KEY=VALUE；空行/整行注释/`export`（含 `export=1`、`export export=1`、tab 分隔）；`KEY = "v"`；未加引号 trim 与 `#` 字面；单/双引号；双引号跨行与 `\\`/`\"`/`\n`/`\r`/`\t`；引号后 `# 注释` 允许、杂物报错；空值；BOM；CRLF/单独 CR（引号外当行尾、引号内保留；CRLF 文件与多行值后的行号不偏移）；ASCII/NBSP 空白边界；`foo`/`FOO` 撞名 warning；非法键错误文案截断且不含值；Unicode；重复键后者覆盖 + warning（>50 截断/计数）；缺 `=`/非法键/未闭合引号（终止扫描）；错误上限停止；文件超 256KiB；值解码后 >64KiB；>10000 项；无键；URL/密码含 `#` 不被截断；`'hero'`/纯 tab/首尾空白 | `dsh-core/src/env_import.rs` 单测 |
| 命令单测 | 导入成功：项目/结构 v1/default 组/三支 `active_version=1`/草稿清空/快照值相等/版本记录 Full/事件 3 条；重名 → conflict 且不落项目；非法结构/缺值/多余键/类型不符 → validation 且不落项目（原子性）；空 groups → validation；项数上限解析期拒绝；apply_publish 中途失败路径依赖 apply 既有 abort 语义（正常输入无可达失败点，不注入故障） | `dsh-core/src/state.rs` 测试模块 |
| API 集成 | 超级管理员导入 200：`GET /structure`、`GET /branches/{b}`（三支 v1、draft 空）、`GET /config` 值、`GET /v1/.../config?format=env`（管理会话）回读并可再次 `parse_env` 得同一映射（全大写键）；**导入 → 删除 → 同名再导入 → 快照一致**；解析错误 422 + detail.errors 行号且项目未创建；>256KiB → 422（非 413）；>10000 项 → 422 且无项目；重名 409；非法项目名 422；PA/GA 403；审计 `project_import_env` 且 detail 不含任何值；warnings/warning_count；项目名 `import-env` 的 GET/DELETE 仍正常；413（>2MB body）框架行为记录 | 新增 `server/crates/dsh-api/tests/http_project_import_env.rs` |
| Renderer | 引号修正单测：`'hero'`、`'`、`\t`、` a `、`a\tb` 导出后再 `parse_env` 回读一致；既有 env 测试不回归 | `dsh-render/src/lib.rs` |
| 契约/schema | `bash scripts/check-contracts.sh`；额外断言 `AuditEntry.action` 含 `project_import_env`（脚本加一条 python 断言或测试） | `scripts/check-contracts.sh` |
| UI e2e | 新建弹窗出现文件选择 → 选临时 `api.env`（含注释/export/双引号/重复键）→ 创建 → 项目选中、切到结构页、单组 default、键顺序/类型 string → 草稿页 dev/test/prod 值一致、稳定版 v1 → 多行值/纯空白值保存草稿后不变（D15）→ 克隆下拉与文件互斥/重开重置 → 非法文件 → 弹窗保持打开且 #modal-err 含行号；409 重复项目文案；超 256KiB 客户端拦截 | 新增 `scripts/ui-e2e-project-import-env.js`（沿用 clone/fill 的 CDP 模式；`DOM.setFileInputFiles({files:[p], objectId})`） |
| 全量回归 | `cargo test --workspace` + `cargo fmt --all -- --check` + `cargo clippy --all-targets --all-features -- -D warnings` + `check-contracts.sh` | — |
| 文档 | docs/02-project.md §2.1 新增「从 .env 导入」；限制/恢复步骤/令牌不恢复/脱敏 `***`/小写键导出大写等 | 人工审读 |

---

## 8. 风险与回退

| 风险 | 缓解 |
| --- | --- |
| 解析规则与用户 `.env` 生态不一致（内联注释、`$` 插值、`export`） | 规则明示在 UI hint 与文档；行级错误可定位；不支持内联注释是「值保真」取舍；`export`/引号/跨行已覆盖；引号后注释已允许 |
| 病态输入（大量未闭合引号）拖慢解析 | 未闭合引号终止扫描；错误达到 50 即停；文件 256KiB 上限；项数 10000 解析期拒绝 |
| 大文件/超多键拖慢 Raft apply | 256KiB 文件上限 + 解析期 10000 项上限；值 64KiB 上限；一次命令写 3 份 v1 快照（与正常发布同量级） |
| 三支自动发布产生 3 条发布事件 | 新项目无订阅者；事件内容是标准 `ValuePublish`；如需静默可后续加 `publish:false` 参数（当前 YAGNI） |
| 误删恢复被误解为完整还原 | 文档与 toast 明确「键+值；类型/分组/secret 不随 .env」；恢复步骤含孤儿 PA/令牌清理提示；脱敏 `***` 说明 |
| 旧节点滚动升级期解码新命令失败 | 与所有新增命令一致：升级窗口内不使用新端点；失败是显式的，不会静默分歧 |
| 解析器把密码等明文写入 Raft/审计 | 设计如此（与普通 string 值一致）；审计不记录值；需要加密时在结构页改 secret 并重填 |
| 多行值在草稿页被压平 | D13 textarea + e2e 回归 |
| 导出/导入引号不保真 | D14 renderer 修正 + 单测 |
| 回退 | 移除路由/UI 文件字段/renderer 修正即可恢复旧行为；已导入项目是普通项目，不受影响；无存储迁移 |

---

## 9. 交叉复核记录（2026-11-18）

三名独立 reviewer（服务端架构 / 解析与安全 / UI·契约·测试）均给 **PASS_WITH_REQUIRED_FIXES**。已处置：

| 级别 | 发现 | 处置 |
| --- | --- | --- |
| P0 | `/api/v1/projects/import-env` 被 PA 矩阵当作项目 `import-env` 的本地端点 → PA 可越权建项目 | 端点移出项目命名空间为 `/api/v1/project-imports/env`；handler 加 `is_super` 防御；集成测试 PA/GA 403 + 项目名 `import-env` 仍可管理 |
| P1 | 静态路由遮蔽合法项目名 `import-env` 的 GET/DELETE（405） | 同上，移出命名空间；不再与 `/projects/{p}` 冲突 |
| P1 | 项数上限只在 apply 触发（429、Raft 载荷放大） | 解析期计数，>10000 直接 422（Validation），停止扫描；测试覆盖 |
| P1 | AuditEntry.action 是封闭枚举，缺 `project_import_env` | schema 补枚举；契约/测试断言 |
| P1 | 全局 CR→LF 会改写引号内 CR | 扫描器只在引号外识别行终止符；引号内 CR/LF 原样保留；测试覆盖 |
| P1 | 未闭合引号可能反复重扫到 EOF | 未闭合引号终止扫描；错误达到 50 停止；测试覆盖 |
| P1 | `PASSWORD="x" # note` 被当行错误、`KEY = "v"` 未定义 | 引号后允许空白 + `#` 注释；RHS 先 `trim_start`；测试覆盖 |
| P1 | 导出引号条件缺 `'`/`\t`/首尾空白 → 导入失真 | D14 修正 `dsh-render` + 单测；计划纳入 |
| P1 | `导出→导入` 键名不保真（renderer 转大写、跨组撞名） | 文档/设计改为「全大写键文本保真」；保留原大小写（部署语义优先）；文档提示小写键/跨组限制 |
| P1 | 多行 string 在草稿页被 `<input>` 压平 | D13 改 textarea；e2e 回归 |
| P1 | 弹窗先关闭导致失败后输入丢失 | D12 `lockOnOk` 保持打开 + `#modal-err` 行级错误；成功才关闭 |
| P1 | 文件/克隆互斥用 disabled 会在重开残留 | 改为双向清空 + `openModal` 每次重置，不使用 disabled |
| P2 | 无幂等键，超时重试 409 | 文档明确 409 语义与 UI 文案；不做静默成功（避免误判） |
| P2 | 命令内 put→delete 批内顺序语义 | 本命令只 put（seed 草稿、publish 清空均为同 key put），无 delete；注释/计划说明 |
| P2 | 创建校验/落库重复 | 抽 `ensure_new_project` + `write_project_base` 共享 helper |
| P2 | 错误弹窗行级展示、读文件失败、暗色文件按钮、成功后页签、409 文案、413 边界、openapi 细节 | 已纳入 §4.4/§5/§7；实现后复核 |
| P2 | 多行值行号/错误 line 语义 | line = 值起始行；测试覆盖 |
| P2 | `env_filename` 注入/长度 | 去控制字符、trim、截断 100 字符；只进 comment/audit |

### 实现后复核（2026-11-18）

两名独立 reviewer（server/core/API 与 UI/renderer/contracts）复核实现，均 **PASS_WITH_FIXES**；findings 已全部修复并复测：

| 级别 | 发现 | 处置 |
| --- | --- | --- |
| P1 | 草稿页多行 string 走 `innerHTML`：HTML 解析丢首个 LF、CR/CRLF 归一化，任何无关「保存草稿」会把多行值写坏 | 改为渲染后 JS 赋 `textarea.value`（`S.draftText`）；json textarea 同法；e2e 增加首字符 LF / 纯空白 / 纯换行断言 |
| P2 | `\` + 字面 LF/CR 在双引号内未计数，后续错误行号偏移 | 转义分支计数（CRLF 不重复计）；新增单测 |
| P2 | 非法项目名在 handler 未预校验，整包命令仍进 Raft 日志后被 apply 拒 | `valid_project_name` 公开并在 handler 预校验（422，不写日志） |
| P2 | openapi 新端点缺 401、200 `warnings` 未 required、缺 `/projects` 互见 | 已补（并补了缺失的 `Forbidden` 响应组件） |
| P2 | 锁定提交期间 Esc/取消/重开导致旧请求误关新弹窗；`modal-ok` 未防重复提交 | 加 `modalSeq`/`modalBusy`：提交中禁止取消，旧请求返回不操作新弹窗；重复点击直接忽略 |
| P2 | 文件/克隆互斥 e2e 断言是假阳性（默认值就是空串）；未测反向 | e2e 预置 `seed` 项目，先选克隆再选文件断言清空 + hint；再测反向 |
| P2 | D15 纯空白/纯换行值无 e2e；无非法 UTF-8 用例 | e2e 增加 `LEAD`/`WS`/`NL` 三键 + 保存后草稿断言；增加 `0xFF` 文件断言中文错误 |
| P2 | 告警 toast 固定写「重复键」，但含大小写冲突告警 | 改为展示首条 warning message + 总数 |
| P2 | `j()` 内 `body` 变量遮蔽请求参数 | 改名 `errBody` |
| — | 聚焦复核 v2（服务端/解析）：PASS_WITH_NOTES，无新 P0/P1 | 已补：引号内行号规则、项数超限优先级、MAX_PROJECTS 429 例外、`saveDraft` 空白值、`j()` detail、错误文案不回显值/整行、大小写撞名 warning、`#modal-err` textContent、openapi 字节说明 |
