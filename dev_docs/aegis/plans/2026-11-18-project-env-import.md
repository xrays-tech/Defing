# 开发计划：新建项目支持「从 .env 文件导入结构与值」（project-env-import）

日期: 2026-11-18
范围确认: 设计文档 dev_docs/design/project-env-import.md v2（交叉复核 P0/P1 已修订）
上游: dev_docs/design/project-env-import.md
执行路线: 单工作区逐 slice 实现，每 slice 后跑对应验证；全部完成后整体验证 + reviewer 对照设计复核
基线: main HEAD `065dfc5`；工作区已有与本任务无关的本地修改（`.gitignore` / `docker-compose.local.yml` / `example/app.py`），**不触碰、不提交**；`cargo test -p dsh-core`、`cargo test -p dsh-api --test http_project_clone` 基线全绿（2026-11-18 实测）

## TDD Route

```text
TDD Route:
- Mode: off
- Decision: skipped
- Strict authority: not applicable（用户未要求 strict TDD；本期为功能开发 + 全量回归）
- Test posture: post-change regression —— 解析器单测、状态机单测、API 集成测试随 slice 落地；UI e2e 最后验证交互；全量回归 cargo test --workspace + check-contracts + fmt/clippy
- Reason: 解析器是新增纯函数（用例密集、可独立断言），状态机是单命令；测试按「实现 + 断言」顺序编写
- Verification: cargo test --workspace + cargo fmt --all -- --check + cargo clippy --all-targets --all-features -- -D warnings + bash scripts/check-contracts.sh + node scripts/ui-e2e-project-import-env.js
```

## 0. 目标与验收

**目标**：新建项目弹窗可选用 `.env` 文件；服务端解析 `KEY=VALUE`，原子创建项目 + `default` 组结构 v1 + dev/test/prod 三个分支相同值并各自发布 v1；失败返回行级错误且不产生项目；误删后可用同名项目 + 同一 `.env` 重建。

**完成定义（DoD）**：

1. `POST /api/v1/project-imports/env` 对超级管理员可用，对 GA/PA 拒绝（矩阵 + handler `is_super` 双防御）；项目名 `import-env` 的既有 GET/DELETE 不受影响；
2. 解析器覆盖设计 §4.1 全部规则（引号内 CR 保留、未闭合引号终止、错误上限即停、>10000 项 422、warning 截断/计数），单测通过；
3. 导入成功：`GET /structure` 为单组 `default`（键保序）；三支 `active_version=1`、`structure_version=1`、草稿为空；`/config` 与 `/v1/.../config?format=env` 可回读；
4. 导入失败（解析/结构/重名/限额）：422/409，项目不存在（原子性）；
5. UI：文件选择与克隆互斥且重开重置；失败弹窗**保持打开**并显示行级错误；成功切到结构页；多行 string 草稿不被压平；
6. `dsh-render` 引号修正后「全大写键 + 特殊值」导出→解析文本一致；存储 schema 补 `project_import_env` 审计动作；
7. openapi/docs 更新；`check-contracts.sh`、`cargo test --workspace`、fmt/clippy 全绿；
8. 实现后 reviewer 复核 findings 全部处置或明确记录为后续项。

**明确不做**：见设计 §1.3（不还原类型/secret/分组元数据、不导入已有项目、不改权限矩阵/数据面/SDK/proto/存储实体）。

## 1. 文件地图

| 文件 | 动作 | 内容 |
| --- | --- | --- |
| `server/crates/dsh-core/src/env_import.rs` | 新增 | 纯解析器 `parse_env` + `validate_import_payload` + `EnvIssue/ParsedEnv` + 单测（§4.1） |
| `server/crates/dsh-core/src/lib.rs` | 改 | `pub mod env_import;` |
| `server/crates/dsh-core/src/command.rs` | 改 | 新增 `Command::ProjectImportEnv { name, groups, values, comment, operator, ts }`（不扩 ProjectCreate） |
| `server/crates/dsh-core/src/state.rs` | 改 | `apply_inner` 新分支；抽 `ensure_new_project`/`write_project_base`；`apply_project_import_env`（复用 apply_publish）；单测 |
| `server/crates/dsh-api/src/lib.rs` | 改 | 路由 `/api/v1/project-imports/env`；`ImportEnvReq`；`import_project_env` handler（`is_super` 防御）；审计 |
| `server/crates/dsh-api/admin/index.html` | 改 | 通用弹窗 `#modal-file-field`（label/input/hint）+ `#modal-err` |
| `server/crates/dsh-api/admin/app.js` | 改 | `openModal` file/lockOnOk 支持；`modal-ok` 回调 `{value, select, file}` + 锁定时异步等待/错误内联；`j()` 透传 detail；`actions.newProjectModal` 文件导入分支 + 互斥清空；`draftStructRowHtml` 多行 string textarea |
| `server/crates/dsh-api/admin/styles.css` | 改 | `#modal-file` 最小样式 + `::file-selector-button` token 配色 |
| `server/crates/dsh-render/src/lib.rs` | 改 | `env_value` 加引号条件补 `'`/`\t`/首尾空白；导出→解析回读单测 |
| `api/openapi.v1.yaml` | 改 | 新增 import-env path + 请求/响应/422/409；创建项目端点互见 |
| `schema/storage.v1.schema.json` | 改 | `AuditEntry.action` 枚举补 `project_import_env` |
| `server/crates/dsh-api/tests/http_project_import_env.rs` | 新增 | API 集成测试（成功/负例/权限/审计/env 回读/误删恢复） |
| `scripts/ui-e2e-project-import-env.js` | 新增 | 无头 Chrome CDP UI e2e（文件上传 / 互斥 / 三支值 / 多行值 / 错误行号） |
| `docs/02-project.md` | 改 | §2.1 新增「从 .env 导入」+ 限制 + 误删恢复步骤 |
| `dev_docs/design/project-env-import.md` | 已改 | v2 交叉复核记录（实现后补复核结论） |
| `dev_docs/aegis/plans/2026-11-18-project-env-import.md` | 本文件 | 计划 |

**零改动**：`proto/`、`sdk/`、`dsh-raft`、`dsh-publish`、`dsh-storage`、权限矩阵逻辑、`scripts/api-surface-test.sh`。

## 2. Slice 划分

| Slice | 内容 | 验证 |
| --- | --- | --- |
| S1 | 解析器 + 单测 | `cargo test -p dsh-core env_import` |
| S2 | 命令 + apply（含共享 helper）+ 单测 | `cargo test -p dsh-core` |
| S3 | API handler/路由/审计 + openapi + 集成测试 | `cargo test -p dsh-api --test http_project_import_env` + `bash scripts/check-contracts.sh` |
| S4 | `dsh-render` 引号修正 + 单测 | `cargo test -p dsh-render` |
| S5 | Admin UI（弹窗字段/锁定提交/互斥/多行 textarea/成功切页） | `node --check admin/app.js` + `cargo build -p dsh-api` |
| S6 | UI e2e | `node scripts/ui-e2e-project-import-env.js` |
| S7 | schema 枚举 + docs + 全量回归 + 实现后复核 | 见 §6 |

## 3. 任务明细

### S1 解析器（`dsh-core/src/env_import.rs`）

1. 定义常量：`ENV_GROUP="default"`、`MAX_ENV_BYTES=256*1024`、`MAX_ENV_ERRORS=50`。
2. 实现字符级扫描器：
   - 去 BOM；**引号外**把 `\r\n`/`\n`/单独 `\r` 当行终止符；**引号内保留 CR/LF**；
   - 行首空白、纯空白/整行注释跳过；`^[ \t]*export[ \t]+` 前缀；
   - 引号外第一个 `=` 切分；key `trim` + `validator::valid_key_name`；
   - value：先 `trim_start()` 判引号；单/双引号（可跨行）；双引号转义 `\\ \" \n \r \t`，其余 `\x` 保留；闭合后允许空白/空白+`#`注释；未闭合 → 值起始行错误并**终止扫描**；
   - 未加引号值 `trim`、`#` 字面；
   - 重复键后值覆盖 + warning（首次行；warning 最多 50 条，`warning_count` 累计）；
   - 值按解码后字节 ≤64KiB；项数 >10000（解析期）→ 422 Validation；错误达到 50 停止。
3. 构造单组 `GroupDef`（key 首次出现顺序）+ `values`（BTreeMap）+ `item_count`。
4. `validate_import_payload(groups, values) -> Vec<String>`：结构合法、非 shared、类型 string、values 恰好覆盖、`validate_value` 通过；供 apply 防御复用。
5. 错误：`Error::validation(摘要).with_detail(json!({"errors":[...],"warnings":[...]}))`；摘要前 3 条 + 总数；所有限额用 Validation（422）。
6. 单测覆盖设计 §7 解析清单（≥25 个断言场景，含边界：256KiB/64KiB/10000/10001）。

**验收**：`cargo test -p dsh-core env_import` 全绿；`parse_env` 无 IO/墙钟/日志。

### S2 命令与状态机

1. `command.rs`：新增变体（字段见设计 §4.2；`BTreeMap` 已可用）。
2. `state.rs`：
   - 抽共享 helper：`ensure_new_project(&self, name) -> Result<ProjectId, Error>`、`write_project_base(&mut self, id, name, now_ms, groups) -> Result<(), Error>`；
   - `apply_project_create` 改用 helper（行为不变）；
   - `apply_inner` 新分支，`ts` 走 `eff_ts`；
   - `apply_project_import_env`：`ensure_new_project` → `validate_import_payload` → comment 校验 → `write_project_base` → 三支 seed 草稿（`draft_rev=1`）+ `apply_publish`（request id `env-import:{name}:{branch}`，comment 缺省 `从 .env 导入`）→ 汇总事件；
   - 失败路径依赖 apply 的 pending abort；本命令只 put、无 delete。
3. 单测（state.rs 测试模块）：
   - 成功：项目/结构/三支 v1/草稿空/快照值/版本记录/3 条事件；
   - 重名冲突且不覆盖原项目；
   - 缺值/多余键/非法结构/空 groups → validation 且 `get_project` 为 None（原子性）；
   - 值类型不符（非 string/非 Value::String）→ validation；
   - apply_publish 中途失败路径由 apply 的 pending abort 保证（正常输入无可达失败点，不做故障注入；不为此加测试钩子）；
   - 10001 项解析期拒绝（S1）即可，state 侧不造大数据。
4. 回归：既有 `Command::ProjectCreate` 构造点无需改（无新字段）；全 crate 测试。

**验收**：`cargo test -p dsh-core` 全绿。

### S3 API + 契约 + 集成测试

1. `ImportEnvReq { name, env_content, #[serde(default)] env_filename: Option<String> }`。
2. `import_project_env`：
   - `is_super(&principal.0)` 防御 → 403；
   - 字节上限检查（≤256KiB）→ 422 Validation；
   - `parse_env` → 422（detail 透传）；
   - filename 清洗：去控制字符、trim、截断 100 字符；空则 None；
   - comment：`从 .env 导入（{file}）` / `从 .env 导入`；
   - `app.write(ProjectImportEnv)`；审计 `project_import_env`（items/branches/filename/warning_count，**无值**）；
   - 200 `{id, branches, imported_items, warnings, warning_count}`。
3. 路由注册 `/api/v1/project-imports/env`（独立命名空间）。
4. openapi：新 path、请求/响应/422/409（含 429 = 项目总数上限，既有语义）/413（框架 body 上限）；`env_content` maxLength 262144（描述注明按 UTF-8 **字节**，非码点）；`POST /projects` 互见一句。
5. schema：`AuditEntry.action` 枚举补 `project_import_env`；**强制**断言（`check-contracts.sh` 加 python 断言或集成测试读 schema 文件显式断言），不能只依赖 $defs 存在性检查。
6. 集成测试 `http_project_import_env.rs`（仿 `http_project_clone.rs` 的 TestServer/login/req 辅助）：
   - 成功：`GET /structure` 组名/default 键顺序；三支 `GET /branches/{b}` v1、draft 空；`GET /config` 值；`GET /v1/.../config?format=env`（管理会话）回读并 `parse_env` 得同一映射；
   - **误删恢复**：导入 → `DELETE /projects/{p}?force=true` → 同名再导入 → `/config` 快照一致；
   - 解析错误（非法键/缺 `=`/未闭合/多行值后错误行号/CRLF 行号不偏移）→ 422 + detail.errors 行号 + 项目不存在；错误文案不含整行/值；
   - >256KiB → 422（非 413）；>10000 项 → 422 且无项目；重名 409；非法项目名 422；
   - PA 403；GA 403（若测试可直接构造 GA 会话则加，否则 PA 足够）；
   - 项目名 `import-env` 的 GET/DELETE 正常（路由不遮蔽回归）；
   - 审计 `project_import_env` 且 detail 不含任何导入值；
   - warnings/warning_count（重复键、`foo`/`FOO` 撞名提示）。
7. `bash scripts/check-contracts.sh`。

**验收**：集成测试全绿 + 契约 OK。

### S4 `dsh-render` 引号修正

1. `env_value`：字符串加引号条件补 `s.trim()!=s || s.contains('\'') || s.contains('\t')`。
2. 单测：`'hero'`、`'`、`\t`、` a `、`a\tb`、`a\rb`、`a\nb` 导出→`dsh_core::env_import::parse_env` 回读一致（全大写键）；既有 `render_env`/`render_env_quotes_special_values` 不回归。
3. `cargo test -p dsh-render`。

**验收**：renderer 单测全绿。

### S5 Admin UI

1. `index.html`：`#modal-file-field`（label/input/hint）+ `#modal-err`（`.field-err`）。
2. `app.js`：
   - `openModal`：`o.file` 显示/设置/清空；每次打开重置 `#modal-select.disabled=false`、`#modal-file.value=''`、`#modal-err` 隐藏；`lockOnOk` 状态；
   - `modal-ok`：select/file 任一可见时回调 `{value, select, file}`；`lockOnOk` 时异步 `await cb`，成功才 `closeModal(true)`，失败写 `#modal-err` 并保持打开（按钮 busy/disabled）；
   - `j()`：`e.detail = body.detail`（错误体 JSON 已读；设计 §5.1）；
   - `actions.newProjectModal`：`file` 配置、互斥清空（file↔select，不 disable）、onOk 分支（大小检查 → `arrayBuffer` + `TextDecoder('utf-8',{fatal:true})` → `/project-imports/env` → 成功设置 `S.project/S.branch/S.pubStruct`、`loadProjects`、`setPane('structure')`、toast；**所有失败抛错**（422 行级/409/读文件），由 modal-ok 写入 `#modal-err`；普通创建/克隆失败同样抛错，弹窗保持打开）；
   - `draftStructRowHtml`：string 且值含 `\n`/`\r` → textarea（D13）；
   - `saveDraft` 空值判定：仅 `raw === ''` 清空/删除；纯空白/纯换行值按值保存（D15）；
   - 无 file/lockOnOk 的既有弹窗路径保持原样。
3. `styles.css`：`#modal-file` padding + `::file-selector-button` token 配色；`#modal-err` 复用 `.field-err`。
4. 构建嵌入：`cargo build -p dsh-api`（`rust_embed` 重新打包 admin 静态资源）。
5. `node --check server/crates/dsh-api/admin/app.js`。

**验收**：手工/e2e 验证导入成功、失败重试、克隆/普通创建回归；多行值保存草稿不压平。

### S6 UI e2e（`scripts/ui-e2e-project-import-env.js`）

1. 复制 `ui-e2e-project-clone.js` 骨架：独立端口 8399 / CDP 9335、临时 key、dev-single 启动、登录。
2. 临时写 `api.env`（含注释、export、双引号、多行值、重复键）：
   ```
   # demo
   export REDIS_HOST=10.0.0.1
   PORT=6379
   WELCOME="hello world"
   PEM="-----BEGIN-----
   line1
   line2-----END-----"
   PORT=6380
   ```
3. CDP：打开新建弹窗 → 填名 `env-demo` → `DOM.setFileInputFiles({files:[p], objectId})` → 断言克隆下拉被清空/可选 → 点创建 → 等 `env-demo` 选中。
4. 断言：toast 含 `导入`/`已发布 v1`；结构页单组 `default`、键 `REDIS_HOST/PORT/WELCOME/PEM`、类型均 string；草稿页 dev 值 `PORT=6380`（后值）、PEM 为 textarea 且内容含换行；切 test/prod 值一致；顶栏稳定版 v1。
5. 多行值回归：在草稿页改一个无关项 → 保存草稿 → `GET /config`（API）断言 PEM 仍含两行。
6. 负例：再开弹窗上传 `BAD_KEY`（无 `=`）→ 弹窗保持打开、`#modal-err` 含 `行`，项目列表无 `bad`；上传同已有项目名 → 409 文案含「删除」。
7. 互斥/重置：选文件后克隆值空；重开弹窗克隆可正常选择且文件为空。
8. 清理：关闭 chrome/server，删除临时文件/目录（finally）。

**验收**：脚本 exit 0，无 FAIL（已实测通过；含首字符 LF / 纯空白 / 纯换行 / 非法 UTF-8 / 双向互斥回归）。

### S7 文档、schema、回归与复核

1. `docs/02-project.md` §2.1：
   - 「从 .env 导入结构与值」操作步骤 + 上限 + 规则（default 组、全 string、三支同值 v1、`#` 字面、引号/跨行）；
   - 恢复步骤：同名项目 + 同一 `.env`；强调 PA/令牌/审计不恢复；历史误删孤儿账号先清理；脱敏 `***` 与大小写限制；
   - 回读方式：`GET /v1/projects/{p}/branches/{b}/config?format=env`（需项目访问令牌/管理会话；令牌不随导入恢复）。
2. 回填设计文档 §9 实现后复核结论。
3. 全量验证：
   ```bash
   cd server && source ../scripts/build-env.sh
   cargo fmt --all -- --check
   cargo clippy --all-targets --all-features -- -D warnings
   cargo test --workspace
   cd .. && bash scripts/check-contracts.sh
   cargo build -p dsh-api   # 嵌入最新 admin
   node scripts/ui-e2e-project-import-env.js
   ```
4. 实现后 reviewer（subagent）对照设计与计划复核 diff；修复 findings；再跑受影响验证。
5. 不提交用户未要求的提交/推送；如用户要求，按仓库既有提交风格分组提交。

## 4. 关键实现细节 / 坑

- **apply 原子性依赖 `apply` 的 pending abort**：`apply_project_import_env` 内不要自行 flush；任一步 `?` 返回即可。
- **apply_publish 读 pending**：`get_branch_state` / `get_structure` 走 `load_merged`，能看到本命令刚 `save_pending` 的草稿与结构；无需先 flush。
- **本命令只 put**：seed 草稿 → publish 清空草稿是同 key put；`flush_pending` 先删后插的批内顺序不影响（无 delete）。
- **三支 request_id 唯一**：`env-import:{name}:{branch}`；项目是新建的，不会与既有发布撞。
- **结构 v1 已是「已发布」形态**：与 clone 创建一致；三支发布后 `structure_version=1`、`active_version=1`。
- **值类型**：`Value::String`；`ItemDef.ty=ValueType::String`，`validate_value` 通过。
- **解析期限额一律 Validation/422**：不用 `Error::limit_exceeded`（映射 429）；解析期先拒绝项数/大小。**apply 侧 `MAX_PROJECTS` 例外**：沿用既有 `limit_exceeded` → 429（普通创建同语义，本期不改）；openapi 注明。
- **filename 只进 comment/audit**：不进 key/结构；去控制字符 + 截断。
- **错误摘要**：UI 现有 `toast(err)` 走中心弹窗；本弹窗用 `#modal-err` 行级展示（最多 5 条 + 总数）。
- **file 互斥**：不用 disabled；双向清空 + 每次 `openModal` 重置。
- **多行 string**：仅当值含 `\n`/`\r` 用 textarea；不要把所有 string 都变 textarea（影响布局与既有交互）。
- **不要动**用户本地未提交的 3 个文件；不要改 `api-surface-test.sh` 的既有断言。
- **`MAX_ENV_BYTES` 与 JSON body**：256KiB 文件 JSON 转义后仍 < 2MB（axum 默认），无需调整 body limit；>2MB 由框架 413。

## 5. 风险与回退

- 解析规则误判真实 `.env`：行级错误 + 文档明示；上线后按反馈补规则（解析器独立，改动局部）。
- 三支自动发布产生版本/事件：与正常发布同路径；新项目无订阅者；如用户要求「仅草稿」，后续可加 `publish:false`（当前不做）。
- 旧节点升级窗口：新端点仅新节点可用；升级窗口内不调用即可；无存储迁移。
- 回退：删除路由注册 + UI file 字段 + renderer 引号修正即可；已导入项目是普通项目，不受影响。

## 6. 交付清单

- [x] S1 解析器 + 单测
- [x] S2 命令 + apply + 单测
- [x] S3 API + openapi + schema + 集成测试
- [x] S4 renderer 引号修正 + 单测
- [x] S5 Admin UI
- [x] S6 UI e2e
- [x] S7 docs + 全量回归 + 实现后复核
- [x] 简报（本计划经交叉审核后提交用户确认，确认后开始开发）
