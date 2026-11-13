# 开发计划：删除项目/分支的前缀隔离修复

日期: 2026-11-13
范围确认: 用户报障（Admin UI 删除项目 `gpu` 后 `gpu-*` 项目一并消失）+ 本地复现确认（证据等级 A，见 §1）
上游: 无既有设计文档；根因/复现在本文件 §1，键布局权威在 `server/crates/dsh-core/src/keys.rs`
执行路线: inline（executing-plans），单工作区逐 slice；每 slice 跑聚焦验证，末尾统一门禁
基线: `main` HEAD `c4c4942`；工作区仅 `.gitignore` 有既存改动（与本修复无关，不纳入提交）

## TDD Route

```text
TDD Route:
- Mode: off（仓库默认，用户未要求 strict）
- Decision: skipped
- Strict authority: not applicable
- Test posture: reproduction-first（已完成临时复现，证据 A）+ post-change regression（T1-T5 固化）
- Reason: 单 owner 修复（键前缀构造 + 状态机删除逻辑），行为边界清楚；验证以回归断言为主，
          不引入 RED/GREEN 仪式
- Verification: cargo test -p dsh-core → cargo test -p dsh-api --test http_project_delete →
                cargo test --workspace → cargo check --workspace --all-targets →
                cargo fmt --all -- --check → cargo clippy --all-targets --all-features -- -D warnings →
                bash scripts/check-contracts.sh → Admin UI 手工三段验证
```

## 0. 目标、验收与边界

- **目标**：删除项目/分支时的键扫描范围**精确等于自身**——项目根键 `p/{id}` + 自身子树 `p/{id}/`；分支子树 `p/{id}/b/{branch}/`。不得命中 `p/{id}-other` 这类兄弟键。
- **验收（A1）**：项目 `gpu`、`gpu-old`、`gpu2` 并存，删除 `gpu` 后：`gpu` 的项目记录/结构/分支/版本全清；`gpu-old`、`gpu2` 的项目记录、结构、分支、版本**全部保留**。
- **验收（A2）**：项目内分支 `dev`、`dev2`、`dev-beta` 并存，删除 `dev` 后 `dev2`/`dev-beta` 的状态与版本保留。
- **验收（A3）**：删除不存在的项目 `gp` → 404 `NOT_FOUND`，且 `gpu`/`gpu-old` 不受影响（存在性校验先于删除）。
- **明确不做**：已误删数据的自动恢复（无备份则不可恢复，见 §7）；**孤儿凭据（PA 账号/访问令牌）的批量检测与清理工具**（需新命令/端点，另立计划，见 §7 R4）；键布局/存储迁移；API 与 Admin UI 改动（已核实无需，见 §1.3）；审计历史回填；项目命名规则放宽或收紧。
- **兼容边界**：
  - 存储键布局**不变**（`p/{id}`、`p/{id}/struct`、`p/{id}/b/{branch}/...` 原样），无迁移、无快照兼容面；
  - 命令变体（`ProjectDelete` / `BranchDelete`）**形状不变**，但 **apply 语义已变**：同一条 `ProjectDelete{gpu}` 在旧节点（裸前缀删）与新节点（`p/gpu/` 删）上结果不同；dsh-raft 无应用状态哈希/结果校验（`dsh-raft/src/store.rs:1400` 仅持久化 `last_applied`），混合版本会**静默分叉**，且默认 stale 读（`dsh-cli/src/main.rs:139-141`）会把旧节点的“已删”结果返回给客户端。因此必须写入**升级纪律：先全集群升级到本修复版本，再删除与其它项目/分支同前缀的名字**（与 `dev_docs/design/project-admin.md:52`、`dev_docs/design/global-admin.md:240` 同一口径，落地到 `dev_docs/deployment-guide.md`）；
  - `project_key` 语义不变（项目记录根键），仅**新增** `project_prefix`（子树扫描前缀）；
  - `branch_prefix` 增加尾部 `/`：全仓调用点仅 1 处（`state.rs:1572`），核验见 §2.4；
  - 对「名字互不为前缀」的项目/分支，行为与现状逐字节一致。

## 1. 复现与根因

### 1.1 复现（临时测试，验证后已删除，未留改动）

dsh-core 状态机层（最接近根因的接缝）：

```text
创建 gpu / gpu-old / gpu2
删除 gpu 前: ["gpu", "gpu-old", "gpu2"]
删除 gpu 后: []              ← list_projects 为空
gpu-old exists=false  gpu2 exists=false
```

分支删除同机制（同一次诊断中发现）：

```text
分支: [dev, dev-beta, dev2, prod, test]
删除 dev 后: [prod, test]    ← dev2/dev-beta 一并消失
```

### 1.2 根因（L2 逻辑 / canonical owner = 键前缀构造）

键布局：项目记录根键 `p/{id}`，子树键 `p/{id}/struct`、`p/{id}/b/{branch}/...`（`keys.rs:5-92`）。

- `state.rs:1462` `let prefix = project_key(id);` → `p/gpu`（**无尾部分隔符**）
- `state.rs:1463` `get_prefix_merged(prefix)` 是**字节前缀**匹配（`state.rs:190-208`；该语义本身正确，`state.rs:3453-3454` 单测已锁定「prefix `p/m` 只命中自己」）
- 于是 `p/gpu-old/...`、`p/gpu2/...` 全部命中并被 `delete_pending`，随后整包 `write_batch` 落盘
- 同型：`state.rs:1572` 用 `branch_prefix`（`keys.rs:90-92`，同样无尾部 `/`）→ 删 `dev` 命中 `dev2`/`dev-beta`

### 1.3 已排除的层（不是 UI / 不是 API）

- Admin UI 删除动作取当前选中项目的**精确 id**，请求 `DELETE /api/v1/projects/{pid}?force=true`（`server/crates/dsh-api/admin/app.js:461-477`）；
- API handler 用路径参数精确构造 `ProjectId` 后下发 `Command::ProjectDelete`（`dsh-api/src/lib.rs:1441-1477`，路由 `:5283`）；
- 因此 UI/API 均无“选中/传参”缺陷，修复点只在 state 层的键前缀构造。

### 1.4 影响面与连带风险

凡「项目 A 的名字是项目 B 名字的前缀」（`gpu` / `gpu-old` / `gpu2`）都触发；分支同理（`dev` / `dev2`）。删除后被波及项目从列表消失（根键被删），与用户观察一致。

被误删的兄弟项目还会留下**可复活的孤儿凭据**（复核新增，中风险）：

- 误删只删 `p/{id}` 子树；其 `adm/pa/{username}` 账号与 `tok/{hash}` 访问令牌不按项目存在性清理（删除逻辑按本项目 id 精确过滤，本就正确）；
- `apply_pa_session_login`（`state.rs:3081-3103`）只校验账号记录存在、**不校验项目是否存在**；数据面令牌校验只比较 `rec.project.0 == pid`（`dsh-api/src/lib.rs:637-638`）；
- 因此**一旦重建同名项目，旧 PA 密码/旧访问令牌自动恢复访问**。运维规则：清理/恢复前**不得重建受影响项目名**；发布说明必须写明（§8），批量检测/清理工具另立计划（§7 R4）。另外 `idx/pname/*` 也会残留，但该索引全仓无读路径（仅 `keys.rs:141`、`state.rs:1447/1466`），无功能影响。

## 2. 修复方案

### 2.1 Change Necessity

`code-change`。这是行为缺陷，无法用文档/配置消解：删除语义必须由状态机实现改正；最小代码边界 = `keys.rs` 的前缀构造函数 + `state.rs` 的两处删除路径（项目、分支），不触碰 API/UI/存储层。

### 2.2 方案（在 canonical owner 修复，不打下游补丁）

1. `keys.rs`：**新增** `project_prefix(id)` = `p/{id}/`，并给 `branch_prefix` 补尾部 `/`；两者加 doc 注释说明「扫描前缀必须带分隔符」。
2. `state.rs::apply_project_delete`：先**精确删根键** `p/{id}`，再按 `project_prefix` 扫描删子树。
3. `state.rs::apply_branch_delete`：调用点不变，`branch_prefix` 已带 `/` 后自动正确。

不采用「扫描后再用 `starts_with("p/gpu/")` 过滤」的写法：那是把错误的前缀语义留在构造处、在下游打补丁，且会继续把裸前缀误当“本项目范围”传播（同类复发面）。修复必须落在“构造扫描前缀”的唯一 owner `keys.rs`。

### 2.3 Minimality Check

- 新增 owner：**无**（`keys.rs` 本就是键形状唯一 owner）；新增函数 1 个（`project_prefix`），与既有 `branch_prefix` 对称，不是新职责。
- 新增分支/fallback/兼容路径：**无**。
- 判定：`sufficient repair`。不改 `get_prefix_merged`（其字节前缀语义被既有单测依赖，职责正确）。

### 2.4 Ripple Signal Triage

- 触发信号：共享/核心逻辑（状态机删除）、持久化键空间、可能的历史数据一致性。
- canonical owner：`keys.rs`（前缀构造）+ `state.rs`（删除命令实现）。
- 下游消费者：`dsh-api::delete_project`（透传，无需改）、Admin UI（透传，无需改）、Raft 复制（命令不变）、快照（全量 KV，不变）。
- 全仓核验（口径扩到裸构造，复核后收紧）：`grep -rn "K_PROJECT\|K_BRANCH\|get_prefix_merged\|project_key\|branch_prefix" server/crates --include=*.rs` → 除定义与精确键读写外，`branch_prefix` 仅 `state.rs:1572` 一处；不存在其它“用项目/分支 id 裸拼前缀做扫描”的站点（`state.rs:480` 的 `list_branches` 走 `K_BRANCH="/b/"`，属安全形）。`project_key` 仅用于精确键读写（`state.rs:248/1446/1462/2724/2995`）。`project_prefix` 为新增，无既有调用。
- 其他前缀扫描点复核（均以 `/` 结尾或为扁平命名空间，**无需改**）：`list_branches`（`p/{id}/b/`，`state.rs:480`）、`version_history`（`p/{id}/b/{branch}/v/`，`state.rs:624-648`，**这是 `.../v/` 扫描的真实归属**；`snapshot_of` `state.rs:500-573` 全程精确键读取，无前缀扫描）、`delete_all_pa_sessions`（`sess/pa/{u}/`，`state.rs:2752-2762`）、`delete_all_ga_sessions`（`sess/ga/{u}/`，`state.rs:2860-2866`）、`list_projects`（`p/` + 过滤含 `/` 的子键）、`K_DATA_TOKEN`（`tok/` 扁平 + 按值过滤 project）、`K_SHARED`/`K_SHARED_DRAFT`（`sh/` 与 `sh-draft/` 不互为前缀）、`K_AUDIT`（按 20 位数字后缀过滤）。

### 2.5 Plan Pressure Test（自检 + 复核后修订）

- owner/contract/retirement 匹配：修复在键构造与删除实现，键布局不变；旧的“裸前缀删子树”路径被替换而非并存，无遗留 fallback。
- 更高层解法：不改存储布局（改布局需迁移，风险远大于收益）；不引入“删除前二次全量校验”的下游补丁。
- 验证范围：core 回归（含兄弟项目结构/分支/版本存活 + `dump_all` 无残留）+ API e2e + UI 手工；覆盖“根键被漏删”这一新风险（T2 断言）。
- 唯一未在代码内消解的风险是**混合版本语义分叉**（见 §0 兼容边界、§7 R5）：仓内无应用状态哈希可依赖，只能用升级纪律 + 发布说明约束。
- 可执行性：4 个源码/测试文件 + 2 个文档，5 个 slice，单会话 inline 可完成。

## 3. 文件地图

| 文件 | 动作 | 内容 |
| --- | --- | --- |
| `server/crates/dsh-core/src/keys.rs` | 改 | 新增 `project_prefix`；`branch_prefix` 补尾部 `/`；`key_shapes` 单测补 2 条断言（`:145-181`） |
| `server/crates/dsh-core/src/state.rs` | 改 | `apply_project_delete`（`:1458-1482`）改为「精确删根键 + 子树前缀删」；`apply_branch_delete`（`:1558-1577`）调用点不变 |
| `server/crates/dsh-core/tests/state_machine.rs` | 改 | 新增 T2/T3/T4 三个测试（邻近既有 `project_delete_removes_everything` `:409-424`） |
| `server/crates/dsh-api/tests/http_project_delete.rs` | 新增 | T5 API e2e：`DELETE /api/v1/projects/gpu?force=true` 后兄弟项目存活（fixture 内联复制 `http_project_admin.rs:23-67/92-143`，tests 文件为独立 crate） |
| `dev_docs/deployment-guide.md` | 改 | §10 安全清单/§11 变更记录补：混合版本删除语义差异的升级纪律 + 误删后的孤儿凭据运维规则（§7 R4/R5） |
| `dev_docs/progress.md` | 改 | 收尾追加一条修复记录（与既有里程碑记录同粒度） |

零改动：`server/crates/dsh-api/admin/app.js`、`admin/index.html`、`api/openapi.v1.yaml`、`schema/storage.v1.schema.json`、`dsh-raft`、`dsh-publish`、`dsh-jobs`、`sdk/*`、`proto/*`。

## 4. 任务分解（执行单元）

### S1 keys.rs：前缀构造（T1）

`keys.rs:38-46` 区域：

```rust
pub fn project_key(id: &ProjectId) -> String {
    format!("{K_PROJECT}{}", id.as_str())
}
/// 项目**子树**扫描前缀：`p/{id}/`（含尾部分隔符）。
/// 注意：`project_key` 是项目记录根键 `p/{id}`，**不可**当扫描前缀用——
/// 裸前缀 `p/{id}` 会命中 `p/{id}-other`（历史 bug：删 gpu 连带删 gpu-old/gpu2）。
pub fn project_prefix(id: &ProjectId) -> String {
    format!("{}/", project_key(id))
}
```

`keys.rs:90-92`：

```rust
/// 分支子树扫描前缀：`p/{id}/b/{branch}/`（含尾部分隔符，理由同 `project_prefix`：
/// 删除分支 dev 不得命中 dev2 / dev-beta）。
pub fn branch_prefix(id: &ProjectId, branch: &BranchName) -> String {
    format!("{K_PROJECT}{}{K_BRANCH}{}/", id.as_str(), branch.as_str())
}
```

`key_shapes` 单测补：

```rust
assert_eq!(project_prefix(&id), "p/order-service/");
assert_eq!(branch_prefix(&id, &b), "p/order-service/b/prod/");
```

验证：`cd server && source ../scripts/build-env.sh && cargo test -p dsh-core key_shapes`。

Retirement Track：无旧路径保留；`project_key` 的“根键”语义保持，裸前缀删子树的用法被移除且不再提供。

### S2 state.rs：删除实现（T2 前置）

`apply_project_delete` 改为：

```rust
        // 根键与子树分开删：`p/{id}` 是项目记录，`p/{id}/` 才是本项目子树。
        // 裸前缀 `p/{id}` 会命中 `p/{id}-other`（删 gpu 连带 gpu-old/gpu2 的历史 bug）。
        self.delete_pending(project_key(id).as_bytes())?;
        for (k, _) in self.get_prefix_merged(project_prefix(id).as_bytes())? {
            self.delete_pending(&k)?;
        }
```

其余（`idx_pname`、PA 账号级联、令牌级联、共享引用注释）保持原样。`apply_branch_delete` 不动代码，仅由 S1 的尾部 `/` 修正语义。

**顺序与确定性**：先删根键再扫子树，两前缀互不重叠；`get_prefix_merged` 返回 `BTreeMap` 有序快照，`delete_pending` 序列确定，各节点重放一致（D16）。

验证：`cargo test -p dsh-core`（既有 `project_delete_removes_everything` 等必须保持绿）。

Repair Track：项目/分支删除范围精确化。
Retirement Track：移除「裸前缀当子树」的错误用法；`branch_prefix` 旧字符串形（无尾 `/`）不再存在，无兼容保留（仓内唯一调用点已同步）。

### S3 dsh-core 回归测试（T2/T3/T4）

沿用 `tests/state_machine.rs` 既有 `sm()`（`:8`）/ `setup()`（`:47-90`）风格：

- **T2 `project_delete_is_prefix_isolated`**：创建 `gpu`/`gpu-old`/`gpu2`；对 **`gpu` 与 `gpu-old` 都**走一遍结构草稿 + `PublishStructure`（各自 `active_version==1`、版本记录落盘）；`ProjectDelete{gpu}` 后断言：
  - 被删侧：`get_project(gpu)` = None、`get_structure(gpu)` = None、`list_branches(gpu)` 空；
  - 被删侧**全键无残留**（防“只删记录不删子树/只删子树不删记录”两种半吊子修复）：`let all = s.dump_all().unwrap();` 断言不存在 `key == b"p/gpu"` 的键，也不存在以 `b"p/gpu/"` 开头的键（覆盖 `/struct`、`/struct-draft`、`/b/`、`/v/`、`/snap`、`/diff`、`/gray-snap` 全部子键）；
  - 存活侧：`get_project(gpu-old)` = Some、`get_structure(gpu-old)` = Some、`list_branches(gpu-old)` 长度 3；
  - 存活侧版本：`get_branch_state(gpu-old, dev)` 的 `active_version == 1` **且** `version_history(gpu-old, dev).len() == 1`（版本记录本身存活，不只指针）；
  - `list_projects()` 的 id 集合 == `["gpu-old","gpu2"]`（字典序，`gpu-old` < `gpu2`）。
- **T3 `branch_delete_is_prefix_isolated`**：项目 `svc`；`BranchCreate` 建 `dev2`、`dev-beta`；`BranchDelete{dev}` 后：`list_branches` == `["dev-beta","dev2","prod","test"]`，且 `get_branch_state(dev2)` 存在、`get_branch_state(dev)` 不存在。
- **T4 `project_delete_unknown_name_is_not_found`**（guard test，**不是本 bug 的回归证据**——修复前已绿）：删 `gp` → `ErrorKind::NotFound`，`get_project(gpu)` 仍存在（锁定“存在性校验先于删除”，防止未来把删除改成“先扫后校验”而重新引入误删）。

验证：`cargo test -p dsh-core`（聚焦跑三个测试名亦可）。

### S4 dsh-api e2e（T5）

新增 `server/crates/dsh-api/tests/http_project_delete.rs`（独立 crate，fixture 从 `http_project_admin.rs` 内联复制，**注意 `start()` 只是 `:19-21` 的 wrapper，实际函数体在 `start_with_cipher` `:23-67` 与 `start_server` `:92-102`**；另复制 `req()` `:104-130`、`admin_login()` `:132-143`。只复制 `:21-66` 会缺 `start_server`，无法编译）：

1. `POST /api/v1/projects` 依次建 `gpu`、`gpu-old`、`gpu2`（admin token）；
2. `DELETE /api/v1/projects/gpu?force=true` → 204；
3. `GET /api/v1/projects` → 含 `gpu-old`、`gpu2`，不含 `gpu`；
4. `GET /api/v1/projects/gpu` → 404；`GET /api/v1/projects/gpu-old` → 200；
5. `GET /api/v1/projects/gpu-old/branches` → 200 且 3 个默认分支。

验证：`cargo test -p dsh-api --test http_project_delete`。

### S5 全量门禁 + 手工验收 + 文档 + 归档

- 全量命令见 §5；Admin UI 手工验收见 §6.2；
- `dev_docs/deployment-guide.md`：§10 安全清单/§11 变更记录补两条——
  ① 升级纪律：**先全集群升级，再删除与其它项目/分支同前缀的名字**（混合版本对同一条删除命令的 apply 结果不同，且无状态哈希校验）；
  ② 误删恢复纪律：曾运行含本缺陷版本的集群，若删除过同前缀项目，**重建同名项目前**必须先恢复快照/备份或清理孤儿 `adm/pa/*`、`tok/*` 记录（否则旧 PA 密码/旧令牌自动恢复访问，§1.4）；
- `dev_docs/progress.md` 追加修复记录（现象/根因/修复/验证）；
- 执行证据（命令与结果摘要）落 `dev_docs/aegis/work/2026-11-13-project-delete-prefix-isolation/20-checkpoint.md`（沿用 `work/<date>-<slug>/10-intent.md`、`20-checkpoint.md` 格式）。

## 5. 验证与门禁

| # | 命令（除 V7 外工作目录 `server/`，先 `source ../scripts/build-env.sh`） | 期望 |
| --- | --- | --- |
| V1 | `cargo test -p dsh-core` | 全绿；T1-T4 通过；既有删除/分支测试不回归 |
| V2 | `cargo test -p dsh-api --test http_project_delete` | T5 通过 |
| V3 | `cargo test --workspace` | 全绿（CI 同口径） |
| V4 | `cargo check --workspace --all-targets` | 无错误（覆盖 tests/ 与 cfg(test)） |
| V5 | `cargo fmt --all -- --check` | 无 diff |
| V6 | `cargo clippy --all-targets --all-features -- -D warnings` | 零警告 |
| V7 | **仓库根目录**执行 `bash scripts/check-contracts.sh` | ALL OK（契约未变，作为门禁回归） |

门禁判定：V1-V7 全绿 + §6.2 手工验收通过 + 计划复核意见全部处理（§10），方可提交；任一失败回到对应 slice。

## 6. 手工验收（对照用户报障路径）

### 6.1 构建

```bash
cd server && cargo build -p dsh-cli   # 二进制 defing 定义在 dsh-cli/Cargo.toml:8-10
# 注意：cargo build -p dsh-api 只重编库，不会重链 defing，手工验收会跑旧状态机逻辑
# Admin 资源由 dsh-api/build.rs:9-14 的 rerun-if-changed 声明，重链时自动带上
```

### 6.2 dev-single + Admin UI 三段验证

```bash
server/target/debug/defing --dev-single --admin-password admin123 \
  --allow-no-master-key --http-addr 127.0.0.1:8384
```

1. UI 新建 `gpu`、`gpu-old`、`gpu2`；
2. 在项目列表选中 `gpu` → 删除（确认弹窗）→ 刷新：`gpu` 消失，`gpu-old`、`gpu2` **仍在**，且能进入 `gpu-old` 看到 3 个默认分支；
3. 在 `gpu-old` 新建 `dev2` 分支 → 删除 `dev` → `dev2` 仍在（分支同型修复）；
4. 另验一遍 `DELETE /api/v1/projects/gpu-old?force=true`（curl）→ `gpu2` 仍在。

## 7. 风险、回滚与数据

- **R1 漏删根键** → 项目“逻辑删除后仍存在”：T2 的 `get_project`/`list_projects` 双断言兜住。
- **R2 `branch_prefix` 语义变化外溢**：全仓 1 处调用已核验（§2.4）；V3/V4 兜底。
- **R3 已误删数据不可恢复**：本修复**只防后续**，不恢复历史。若生产已发生，需从 Raft 快照/备份恢复（独立运维动作，不在本计划范围）；发布说明须写明（§8）。
- **R4 孤儿凭据可复活（复核新增，中风险）**：被 bug 误删的兄弟项目的 `adm/pa/*`、`tok/*` 残留；因 PA 登录不校验项目存在、数据面令牌按项目名匹配，**重建同名项目会让旧凭据自动获得访问**（§1.4）。本计划**不**做检测/清理工具（新命令/端点属新面，另立计划），但必须：发布说明 + deployment-guide 运维规则（清理/恢复前不得重建同名项目）。检测入口现状：仅能按 `adm/pa/`、`tok/` 扫值过滤（无现成 CLI/API）。
- **R5 混合版本语义分叉（复核新增，高，需靠升级纪律消解）**：`ProjectDelete`/`BranchDelete` 载荷未变但 apply 语义变了；dsh-raft 无应用状态哈希（`dsh-raft/src/store.rs:1400` 只存 `last_applied`），旧节点按裸前缀删、新节点按 `p/{id}/` 删 → 升级窗口内删除同前缀名字会**静默分叉**，且旧节点默认 stale 读会把“已删”结果返回。约束：**先全集群升级，再做此类删除**；写入 deployment-guide §10/§11 与发布说明。不做协议版本门控（属新面，超出本次修复）。
- **R6 前缀重名项目在生产存在**（`gpu` + `gpu-old`）：修复后删除行为正确，不改命名规则、不需数据迁移。
- **回滚**：单提交 revert 即可；键布局与命令形状未变，回滚不涉及状态迁移；已按新逻辑删除的数据不受回滚影响（回滚后旧逻辑的误删面重新暴露，需同步回滚升级纪律说明）。
- **发布说明**：修复“删除项目/分支误伤同前缀兄弟”的缺陷；此前被误删的项目需从备份恢复；被波及项目的 PA 账号/访问令牌可能残留为孤儿记录且可复活（§1.4 / R4）。

## 8. 提交与归档

- 提交粒度：1 个修复提交（`fix(core): 项目/分支删除按分隔符精确限定子树，修复 gpu 误删 gpu-*`），含 4 个源码/测试文件；文档记录（计划 + deployment-guide + progress）随附或单独 `docs:` 提交（按仓库惯例）。
- 归档：本计划文件 + `dev_docs/aegis/work/2026-11-13-project-delete-prefix-isolation/20-checkpoint.md`（验证证据）。
- 不修改 ADR/baseline：无架构决策变更（键布局与契约不变），但升级纪律属运维文档增量。

## 9. 门禁检查清单（复核用）

- [ ] 修复点位于 `keys.rs`/`state.rs`，未在 UI/API 打补丁
- [ ] 删除范围 = 根键 + 带 `/` 的子树前缀，无裸前缀残留
- [ ] `branch_prefix` 尾部 `/` 已加，且全仓调用点已核对（仅 1 处）
- [ ] T1 锁定前缀形状；T2/T3 断言兄弟项目的结构、分支、版本**存活**；T4 明确标注为 guard test（非 bug 回归证据）
- [ ] T2 断言被删项目根键消失**且** `dump_all` 无 `p/gpu/` 前缀残留（双向锁定半吊子修复）
- [ ] 无键布局/命令形状/契约/API/UI 变更；**混合版本分叉风险已写入 deployment-guide 升级纪律**（不得再写“无滚动升级风险”）
- [ ] 发布说明/deployment-guide 覆盖“历史误删不可恢复 + 孤儿 PA/令牌可复活 + 重建同名项目禁令”
- [ ] V1-V7 与 §6.2 手工验收全部留证（V7 在仓库根目录执行）
- [ ] 手工验收使用的二进制由 `cargo build -p dsh-cli` 重链（非 `-p dsh-api`）

## 10. 复核记录（独立复核 subagent，2026-11-13）

复核结论：**需修改后执行**（代码切片 S1/S2 原样可执行；文档/风险面按下列处置修订）。

| 级别 | 问题 | 处置 |
| --- | --- | --- |
| 高 | 命令形状不变 ≠ 无滚动升级风险：新旧节点 apply 语义不同且无状态哈希校验，混合版本会静默分叉 | 已改 §0 兼容边界、§2.5、§7 R5、§9；新增 deployment-guide 升级纪律（S5） |
| 中 | 孤儿 PA 账号/令牌可复活（重建同名项目 = 旧凭据恢复访问） | 已升级 §1.4 风险描述，§7 R4 + §8 运维规则；清理工具明确列为后续计划（不做） |
| 中 | §6.1 `cargo build -p dsh-api` 不重链 `defing`，手工验收会跑旧二进制 | 已改为 `cargo build -p dsh-cli`，并加警示注释 |
| 中 | §5 表头规定工作目录 `server/`，但 V7 脚本只在仓库根存在 | 已把 V7 单列为仓库根目录执行 |
| 中 | §2.4 把 `.../v/` 前缀扫描归给 `snapshot_of`（实际是 `version_history`） | 已更正，并分别标注 `snapshot_of` 为精确键读取 |
| 低 | 行号偏差（app.js 461-477、apply_project_delete 1458-1482、既有测试 409-424、`sm()` :8） | 已全部校正 |
| 低 | S4 fixture 只复制 `:21-66` 缺 `start_server`，无法编译 | 已改为 `:23-67/92-143` 并说明 `start()` 是 wrapper |
| 低 | T2 未正向锁定“被删项目自身子树清空”，且缺版本记录存活断言 | 已补 `dump_all` 全键断言、`version_history(...).len()==1`、对 `gpu` 也发布一次 |
| 低 | T4 是 guard test，不是本 bug 回归证据 | 已明确标注，避免误当覆盖证据 |
| 低 | §2.4 核验 grep 覆盖不到 `state.rs:480` 等裸构造 | 已扩口径为 `K_PROJECT\|K_BRANCH\|get_prefix_merged\|...` |

复核确认无误的关键点（摘要）：根因与影响面成立；`p/{id}/` 不含根键、根键必须单独删；两前缀不相交、`BTreeMap` 有序遍历、单事务 `write_batch` → 重放确定；分支侧无 `p/{id}/b/{branch}` 精确键，加 `/` 不会漏删；级联（`idx/pname`/PA/令牌）不受影响；`branch_prefix` 全仓仅 1 处调用；键布局/命令/快照/`proto`/`openapi`/`schema`/SDK 无形状依赖；既有测试无“依赖前缀连带删除”的断言。
