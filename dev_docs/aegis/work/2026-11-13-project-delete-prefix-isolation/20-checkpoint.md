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
