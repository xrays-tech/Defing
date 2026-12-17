# 字段引用装配（{field_name}）本轮开发落档

## 流程记录
1. 并行生成 5 份方案：`proposal-1.md` ~ `proposal-5.md`（均含完整 e2e 测试预案）。
2. Oracle 评估：`oracle-evaluation.md` —— **proposal-1（发布时物化派）** 胜出（49/60），吸收 P2/P3/P4/P5 的激活式词法、硬错误分层、共享级联按分支去重、错误 diagnostics 兼容、UI 预览等。
3. 定版规格：`final-plan.md`（含首轮 A 类阻塞修复与 B 类定版）。
4. 交叉验证门禁：`oracle-cross-review.md` —— PASS WITH CONDITIONS；BLK-1（直接共享引用影响面 refs_shared）、BLK-2（dependencies_dirty 空草稿以 active+raw 重算）、NB-1（结构发布前向校验）已回填 `final-plan.md` §4 并落地实现。

## 已落地能力
- `{key}` / `{group/key}` / 已发布共享 key 直接引用；激活式词法（JSON/`${var}`/`{{literal}}` 兼容）；`{{`/`}}` 转义。
- 发布/灰度/共享 Auto 级联物化；raw/gray-raw 稀疏旁路；快照存最终值，全部输出入口零改动一致。
- 共享绑定 + 直接引用 + 共享 string 模板；Auto 级联每分支单版本 + 活跃灰度刷新 + gray 事件；Manual dependencies_dirty 空草稿重算。
- secret 全禁引用（硬错误）；语法/secret/环为硬错误（Warn 不降级）；普通错误 Block 422（errors + diagnostics）/ Warn 保留 raw + warnings。
- 预览端点 `POST /api/v1/projects/{p}/branches/{b}/preview`（纯读、secret 掩码）；Admin 草稿页「预览装配」按钮。
- 回滚/灰度转正下量/结构发布前向校验与 gray-raw 前移/版本裁剪/分支克隆/重启持久化 raw 生命周期完整。
- 契约：proto 无变更；openapi 增 preview 与 warnings/422；schema 增量 TemplateLayer/dependencies_dirty。

## 验证记录（全部通过）
| 命令 | 结果 |
|---|---|
| `cd server && cargo fmt --all -- --check` | FMT_OK |
| `cd server && cargo clippy --all-targets --all-features -- -D warnings` | CLIPPY_OK |
| `cd server && cargo test --workspace` | TEST_OK（全绿） |
| `./scripts/check-contracts.sh` | ALL CONTRACTS OK |
| `BIN=server/target/debug/defing bash scripts/interpolation-demo.sh` | ALL INTERPOLATION DEMO OK |
| `BIN=... bash scripts/dev-single-demo.sh` | DEV_DEMO_OK |
| `BIN=... bash scripts/gray-demo.sh` | GRAY_OK |
| `BIN=... bash scripts/g1-policy-demo.sh` | G1_OK |
| `BIN=... bash scripts/cluster-demo.sh` | CLUSTER_OK |

## 验收方式
- 单命令复验核心功能：`cd /home/alex/Projects/Defing && BIN=server/target/debug/defing bash scripts/interpolation-demo.sh`
- 使用文档：`docs/10-interpolation.md`
- 开发结果落档：`dev_docs/progress.md` 新增「功能：字符串字段引用装配（{field_name}）」段。
