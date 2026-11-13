# 检查点（TodoCheckpointDraft）— project-delete-prefix-isolation 2026-11-13

关联计划：`dev_docs/aegis/plans/2026-11-13-project-delete-prefix-isolation.md`

## 当前 todo

1. ✅ S1 keys.rs：`project_prefix` 新增、`branch_prefix` 补尾部 `/`、`key_shapes` 断言
2. ✅ S2 state.rs：`apply_project_delete` 精确删根键 + `p/{id}/` 子树
3. ✅ S3 dsh-core 回归：T2 项目隔离 / T3 分支隔离 / T4 404 guard
4. ✅ S4 dsh-api e2e：`tests/http_project_delete.rs`
5. ✅ S5 全量门禁 V1-V7
6. ✅ S5 真实 Admin UI 无头验收（删 `gpu` / 删 `dev`）
7. ✅ S5 文档：deployment-guide §10/§11、progress.md
8. ⏳ 本地提交（1 个 fix commit）

## 变更文件

| 文件 | 变更 |
| --- | --- |
| `server/crates/dsh-core/src/keys.rs` | 新增 `project_prefix`；`branch_prefix` 加尾部 `/`；`key_shapes` +2 断言 |
| `server/crates/dsh-core/src/state.rs` | `apply_project_delete`：删根键 `p/{id}` + 扫 `p/{id}/` 子树 |
| `server/crates/dsh-core/tests/state_machine.rs` | 新增 `publish_structure_v1` 辅助 + T2/T3/T4 |
| `server/crates/dsh-api/tests/http_project_delete.rs` | 新增 Admin UI 同链路 e2e |
| `dev_docs/deployment-guide.md` | §10 升级/误删纪律两行；§11 删除范围变更一行 |
| `dev_docs/progress.md` | 追加修复记录 |
| `dev_docs/aegis/plans/2026-11-13-project-delete-prefix-isolation.md` | 计划（含复核记录 §10） |

## 已完成 / 证据

- 基线：`main` HEAD `c4c4942`；仅 `.gitignore` 有既存改动（未纳入本次提交）。
- 修复前复现：临时状态机测试（已删除）——创建 `gpu/gpu-old/gpu2`，删 `gpu` 后列表为空；分支 `dev/dev2/dev-beta` 删 `dev` 后只剩 `prod/test`。
- V1 `cargo test -p dsh-core` → 全绿（含新增 T2/T3/T4，lib `key_shapes` 通过）。
- V2 `cargo test -p dsh-api --test http_project_delete` → 1 passed。
- V3 `cargo test --workspace` → exit 0，47 个 `test result: ok`，无 FAILED（日志 `.tmp/v3-workspace-tests.log`）。
- V4 `cargo check --workspace --all-targets` → exit 0（`.tmp/v4-check.log`）。
- V5 `cargo fmt --all -- --check` → exit 0。
- V6 `cargo clippy --all-targets --all-features -- -D warnings` → exit 0，零警告（`.tmp/v6-clippy.log`）。
- V7 仓库根 `bash scripts/check-contracts.sh` → `ALL CONTRACTS OK`（`.tmp/v7-contracts.log`）。
- UI 验收：`cargo build -p dsh-cli` 后以无头 Chrome 驱动真实 Admin UI（脚本 `.tmp/ui-e2e-delete-prefix.js`，不入库）：
  - 删除 `gpu` 前确认弹窗文案「确认删除项目 gpu」，删除后 chips = `["gpu-old","gpu2"]`；
  - `gpu-old` 建 `dev2` 后删 `dev`，分支下拉 = `["dev2","prod","test"]`；7 项断言 ALL PASS，exit 0
    （日志 `.tmp/ui-e2e-delete-prefix.log`）。

## 偏差

- 无。计划 §10 复核意见（1 高/4 中/5 低）已全部落地：构建二进制改为 `dsh-cli`、V7 在仓库根执行、
  `deployment-guide` 升级纪律与孤儿凭据规则、T2 `dump_all` 残留断言、版本记录存活断言、行号校正。

## 阻塞项

- 无

## 下一步

- `git add` 源码/测试/文档（不含 `.gitignore` 既存改动、不含 `.tmp/` 产物）→ 单个 fix commit；
- 不 push（待用户确认发布动作）。

## 生产更新记录（2026-11-13，systemd 单进程）

**生产档案**：`ru_deployer/docs/defing-systemd.md` —— 172.16.39.47，`defing.service`（单进程、单 Raft voter，node_id 2），
二进制 `/opt/defing/defing`，数据 `/var/lib/defing/dsh.redb`，备份 `/var/backups/defing/`。

**更新策略（最小外科，不整树升级）**：生产运行时为 `061c91d`（9/1 构建），与 main HEAD 相差 78 个提交
（含 openraft 0.10 / 快照 v2 演进），直接上 HEAD 需迁移评估 → 以 `061c91d` 为基座只回移本修复：
- 本地 worktree 分支 `prod/fix-delprefix-20261113`，提交 `277fbb2`（仅 keys.rs/state.rs 两处 hunk，+15/-3）
- 构建：`scripts/build-linux-x86.sh`（cargo-zigbuild，x86_64-unknown-linux-gnu），产物
  `.tmp/prod-patch/bin/defing-linux-x86_64`，sha256 `6cca523816aafd5a0758411e568689400a1e8f3720f18613ace1976e72609618`
- glibc 最高符号 GLIBC_2.30（生产 Ubuntu 24.04 / glibc 2.39 兼容）

**上线前本机验证（同一 sha256 工件）**：
- 修复行为（dev-single 新数据）：删 `gpu` 后 `gpu-old`/`gpu2` 存活；删 `dev` 后 `dev2` 存活
- 生产备份数据副本（20261113T033007Z）：集群参数启动成功，`readyz` = `Leader`，`healthz.build.commit=277fbb2`

**生产变更步骤与结果**：
1. 热备份：`systemctl start defing-backup.service` → `/var/backups/defing/20261113T084821Z`（verify OK）
2. 旧二进制备份：`/opt/defing/defing.bak-20261113T084822Z`（sha256 `d06518ed…`）
3. 上传 → `/opt/defing/defing.new`，sha256 与本地一致（`6cca5238…`）、`--version` = defing 0.1.0
4. `mv` + `systemctl restart defing`；轮询 `readyz` 至 `state=Leader`，`journalctl -p warning` 无条目
5. 更新后核对：`healthz/readyz` commit=`277fbb2`；项目清单与更新前一致（10 个项目，无增减）；
   members 仍为单 voter `{2}`；公网 `https://defing.do.top/{healthz,readyz}` 均返回 `277fbb2`/Leader
6. 更新后备份复验：`/var/backups/defing/20261113T084855Z`（verify OK，1524 rows）

**回滚路径**：`cp -a /opt/defing/defing.bak-20261113T084822Z /opt/defing/defing && systemctl restart defing`；
数据回滚用 `/var/backups/defing/20261113T084821Z/dsh.redb`（仅在数据损坏时）。

**未做**：未在生产写入任何测试项目（修复行为由同 sha256 工件在本机端到端验证）；生产未做
「创建 gpu/gpu-old 后删除」的实弹烟测（如需可另行执行并清理）。

**清理**：本机生产数据副本（`.tmp/proddata`、`.tmp/prodrun`）已删除；保留工件与回移 patch 供复核。
