# 字段引用装配（{field_name}）交叉验证评审报告（Oracle Cross-Review）

- 评审日期：2026-12-17
- 评审对象：final-plan.md（被选方案 proposal-1 + oracle-evaluation.md A/B 修订的定版规格）
- 交叉验证输入：_brief.md（需求与代码库事实）、proposal-1.md、oracle-evaluation.md
- 核验方式：对关键源码逐点抽查实证（非仅凭文本互证），证据见括号内 文件:行

## 0. 结论

**PASS WITH CONDITIONS**——方向与主体规格可进入开发，但存在 **2 项阻塞级澄清（BLK-1/BLK-2）** 与 **1 项定版回填（NB-1）**，须在开发启动前落定；其余为开发中落实/验收项。落定后无需再评审，可直接开工。

---

## 1. 首轮 A 类阻塞闭环核验（5/5 已闭环，均有代码实证）

| # | 事项 | 实证 | final-plan 落实 | 判定 |
|---|---|---|---|---|
| A1 | publish_blocked = HTTP **422**（非 409） | dsh-api/src/lib.rs:257-266：`NoDraft→CONFLICT(409)`、`Validation/PublishBlocked/CycleRef→UNPROCESSABLE_ENTITY(422)`；openapi.v1.yaml publish/structure-publish/shared-publish 已写 422 | §1 状态码与 warnings（A1/A3）明确 422；错误映射已有 `CycleRef→422` 可直接复用 | ✅ 闭环 |
| A2 | 共享草稿 delete 必须改 delete_pending | state.rs:2515 `apply_shared_publish` 用 `self.store.delete(shared_draft_key(...))` 物理删除，绕过 pending_ops；对照 apply()（state.rs:1051-1067）Err 即丢弃 pending → 现状级联失败时草稿已丢；apply_shared_delete 用的才是 delete_pending | §1 B8 末句明确定版"共享草稿删除必须改 delete_pending" | ✅ 闭环 |
| A3 | warnings 随 apply 结果透传 | dsh-publish/src/lib.rs publish()：apply 后从**已清空** value_draft 重算 warnings（Warn 模式返回垃圾告警）；state.rs apply_publish:2140 / apply_gray_publish:2270 `_warnings` 被丢弃；ApplyOutcome = Result<Vec<PublishEvent>, Error> 无告警通道；WriteAck{version,events}（dsh-raft/types.rs:32-35）、WriteOutcome（raft.rs:221-224）、WriteAck 构造点 store.rs:1822/1847 | §1 定版"StateMachine 瞬态 last_warnings + WriteAck/WriteOutcome warnings 透传（serde default）"；WriteAck 非日志载荷（仅 client_write 响应体），加 serde default 字段 wire 兼容；store.rs 两处构造点同步即可 | ✅ 闭环（实现注意点见 NB-3） |
| A4 | e2e 全量草稿语义 | materialize_resolved（state.rs:2014-2108）草稿=非 secret 值完整来源；admin/app.js:1306 saveDraft 结构全量逐行收集；PUT draft 为合并更新 | §1 全量草稿（A4）：脚本先 GET branch_detail 合并再 PUT | ✅ 闭环 |
| A5 | 结构发布 gray-raw 同步前移 | apply_publish_structure（state.rs:1783-1795）：gray 活跃时 gray_next=vno+1，save gray-snap 新序号并 delete 旧键——gray-raw 不随移将错位 | §1 B9 明确"结构发布会把 gray-snap 序号前移时同步前移 gray-raw，并把 active raw 复制到新版本 raw" | ✅ 闭环 |

## 2. 首轮 B 类定版核验（4/4 已定版，2 项有内部一致性缺口 → BLK/NB）

| # | 事项 | 实证与判定 |
|---|---|---|
| B6 激活式词法 | 已定版且自洽：无合法候选 token → 整串字面量（`{"a":1}`/`${var}`/`{{literal}}` 原样）；有候选 → 严格解析。**注意**：`{}`/`{base_url`（未闭合）单独出现因"无合法候选"也按字面量——覆盖了 proposal-1 §7 边界表的 empty-ref/unclosed-ref 行为，属**有意收紧**，e2e 断言必须以 final-plan B6 语义为准（见 NB-4）。 |
| B7 裸名歧义 | 已定版：同组优先 → 全项目唯一 → 多候选 ambiguous（不回落共享）→ 无槽位回落已发布共享库 → undefined。槽位存在但未设值不回落共享（undefined/target unset），确定性成立。**但④（直接共享引用）引出 BLK-1。** |
| B8 共享模板 | 已定版保留 P1 语义（共享 string 值按消费分支命名空间解析）+ 分支去重单版本 + 灰度同步刷新 + Manual 标记 dependencies_dirty。**"受影响分支"的检测机制未写死 → BLK-1。** |
| B9 raw 键契约 | 已定版且与代码吻合：`raw/`、`gray-raw/` 在分支子树内（keys.rs branch_prefix = `p/{p}/b/{b}/`，state.rs:1673-1677 apply_branch_delete 按 branch_prefix 扫删 → 分支/项目删除自动回收，无顶层孤儿）；version_history 只扫 `v/`（state.rs:628-655）不受影响；prune_versions（state.rs:754-800，dsh-jobs/src/lib.rs:25-46 在 apply 外持写锁 store.delete）需补删 raw 键；rewrap 不涉及 raw（不含密文）成立；dump/restore 走 get_prefix_merged(b"") 全量覆盖。 |

## 3. 阻塞项（开发启动前必须修正/澄清）

### BLK-1 ④"直接共享引用"的级联影响面检测未定义（功能正确性 + 数据守卫双缺口）

- 实证：`shared_usage`（state.rs:2625-2643）**只扫 shared_bindings**。命名空间④允许 `{key}` 无项目槽位时直接引用"已发布共享库同名 key"，不经绑定。于是四处依赖 usage 集的机制对直接引用**全部失效**：
  1. 共享 Auto 级联"对受影响分支整分支重算"找不到直接引用分支 → 共享值更新后这些分支输出**保持旧值**，直接违背用户核心需求（"引用共享字段的值…自动引用最新的值装配"）；
  2. 灰度刷新同样漏；
  3. Manual 模式 dependencies_dirty 标记漏 → 分支下次发布也不重算；
  4. `apply_shared_delete` 守卫只查绑定（state.rs:2601-2618）→ 仍被模板直接引用的共享项可被删除，语义不一致。
- 最小修订（二选一，写死进 final-plan §1）：
  - **方案 a（推荐）**：解析成功时把该版本实际引用的共享 key 集持久化（并入 raw 层信封，如 `{templates, refs_shared}`，schema 同步增量），影响面 = shared_usage ∪ {active 版本 refs_shared 含该 key 的分支}；SharedDelete 守卫与 Manual 标记同取并集。精确、无误伤；旧版本无字段视为空（绑定路径零影响）。
  - **方案 b**：一期**降级④**（仅绑定引用可被引用，直接引用列为二期），e2e 删除直接引用级联场景。
  - （不推荐"扫全部分支 raw 层裸名 token"做影响面：槽位存在但未设值的分支会被误判为受影响，Block 策略下造成跨项目误阻断。）

### BLK-2 dependencies_dirty 触发的"空草稿发布"物化基底未定义（数据丢失级陷阱）

- 实证：materialize_resolved 以草稿为非 secret 值**完整来源**（state.rs:2014-2108，oracle-eval F3）；"分支下次空草稿也可发布重算"若直接以空草稿走 materialize_resolved，非共享本地值全部从快照消失。
- 最小修订：final-plan 明确定版——dependencies_dirty 触发的发布（草稿为空）以 **active 快照为基底 + 最新共享值 + raw 层**重算（复用级联重算例程，与 proposal-1 §4.3-F 同一路径）；发布守卫两处同步改为 `value_draft.is_empty() && !bindings_dirty && !dependencies_dirty`（state.rs:2127、2268）。

## 4. 非阻塞问题与最小建议（条件项）

- **NB-1（定版回填）结构发布前向校验在 final-plan 缺失**：proposal-1 §4.3-G 有"删/改被引用字段按 policy Block/Warn 前向校验"，proposal-1 §9-D9 与 oracle 门禁"结构演进"都依赖它；final-plan §1 只写了 raw 复制与 gray-raw 前移。需回填该条款，或明确降级为"仅下次发布拦截"并同步删除 e2e 结构演进 Block 断言。不回填会造成开发理解分歧。
- **NB-2 灰度刷新建议补发 gray=true 事件**：级联原地覆盖 gray-snap 同 seq 不产生事件，灰度客户端（Q4 契约：gray 事件不按版本过滤，apply_gray_publish 注释实证）无法被通知，只能等重连/重拉；建议刷新灰度时发一条 gray=true 事件（version=active_version），与 Q4 补发语义一致。
- **NB-3 last_warnings 瞬态生命周期**：apply() 入口清零（防 DraftUpdate 等后续命令带上一次 Publish 的旧告警）；dev-single 路径（raft.rs write_command）须在写锁 guard 作用域内读取（当前 guard 在广播前 drop，last_warnings 读取要放进作用域）；store.rs:1847 构造点同步捕获；幂等重放返回空 events → warnings 为空（可接受，文档注明）。
- **NB-4 激活式词法边界对齐**：final-plan B6 覆盖 proposal-1 §7 的 `{}`/未闭合行为（改为字面量）；"JSON 值内含合法 `{name}` 会进入严格模式、可能 Block"需写入文档（转义 `{{name}}`）；拼写错误无闭合时静默字面量属已接受取舍，UI 助手是主要缓解。e2e 与单测断言以 B6 为准。
- **NB-5 现有回归面（可预期，须排期）**：①共享级联从"逐 usage 多版本"改"每分支单版本"（oracle-eval F5 实证现状逐 usage cascade_to_branch），state_machine.rs / g1-policy-demo.sh / seed-demo.sh 相关版本号断言需更新；②prune_versions 测试（state_machine.rs:2633/4120-4193）需补 raw 键断言；③g1-policy-demo.sh:38 的 warnings 非空断言在 A3 修复后仍绿（Warn 告警从"全量 required but unset 垃圾"变为真实 errs，非空性保持）。
- **NB-6 混跑集群纪律**：旧节点不解析/不写 raw 键，且对 BranchState 未知字段 rewrite 会丢 dependencies_dirty（serde 默认容忍未知字段）——沿用仓库既有"全集群升级后启用"纪律，final-plan 补一句话（proposal-1 §5.2 已有）。
- **NB-7 e2e 落地要点全部有据可依**：dev token 日志行 `开发数据面 token = `（dsh-cli/main.rs:854）、灰度头 X-Dsh-Instance/X-Dsh-Labels（lib.rs:2916/2952）、SSE 有界重试模式（dev-single-demo.sh:74-89）、密文特征串扫描（Ciphertext{edek,ct,...} model.rs:66-77，建议扫 edek/ct 字段串）、422 断言、raw 键无孤儿、双状态机字节级 dump 断言。CI e2e job 串行模式实证（.github/workflows/ci.yml:183-208）。
- **NB-8 契约增量最小化可行**：openapi 现有 PublishBlocked response 已是 422（openapi.v1.yaml:312/360/577），只需加 preview 路径与 diagnostics 描述；schema 加 TemplateLayer 信封 + BranchState.dependencies_dirty（BranchState 现缺 draft_rev/gray_seq 的旧缺口 F16 按定版不顺手重构）；check-contracts.sh 只做 $defs 存在性/audit 枚举校验，无需改脚本。
- **NB-9 其他实现注意**：MAX_DIFF_BYTES(1MiB) 未被任何路径强制（grep 全仓），与 4MiB 展开总预算无冲突；preview 掩码不需 cipher（apply_secret_policy reveal=false 仅替换 ***，lib.rs:2253-2270），不提供 reveal 即无新增解密面；json 紧凑化用 serde_json（键序确定）、float 用 ryu 最短表示，确定性成立；apply 不读 cipher/墙钟/请求的约束与现状一致（ts 由 API 注入命令字段，重放 eff_ts 回退）。

## 5. 需求覆盖与全部输出入口判定

- **用户需求覆盖**：字符串字段（string 非 secret 宿主）用 {field_name} 引用项目内其他字段 + 共享字段（绑定与直接引用均支持，待 BLK-1 落定机制）；发布/灰度发布/共享 Auto 级联三处物化 → 快照存最终值 → **全部输出入口**（/snapshot、/v1/.../config 四格式、管理面 /config、gRPC、SSE watch、gRPC watch 重放、Admin、SDK、CLI/导出）读同一快照零改动零漂移（watch/SSE 重放=相邻快照 diff，grpc.rs:270-300、lib.rs:4947-5005 实证；发布事件 changes=apply 内物化后 diff）。"发布后输出处自动最新值"由"改源字段须再发布 + 共享 Auto 自动级联"达成，语义自洽且已做预期管理。
- **secret 安全**：全禁引用 + 掩码体系零新增解密面（apply 无密钥约束吻合，apply_secret_policy/grpc value_to_proto 实证）；泄漏红线（明文+edek/ct 特征串）进入门禁。
- **未定义行为排查**：escaped braces/歧义/循环/secret/限额/旧数据字面量/回滚保真/灰度刷新均有定版；唯 BLK-1（直接引用影响面）与 BLK-2（空草稿发布基底）为残留未定义行为。

## 6. e2e 门禁充分性

final-plan §3 六条门禁与 oracle 门禁 6 条对齐良好（fmt/clippy -D warnings/test --workspace/check-contracts/interpolation-demo.sh/文档落档）。确定性（双状态机字节级）、泄漏红线、raw 生命周期无孤儿、全输出入口一致性、共享 Auto/Manual、灰度刷新、回滚、secret 拒绝均在列。**前提**：按 BLK-1/BLK-2/NB-1 修订后，把以下场景枚举补进脚本与单测——结构演进（Block/Warn 按 NB-1 决议）、歧义/环矩阵、`{}`/未闭合的字面量语义（B6）、直接共享引用级联与 SharedDelete 守卫（若保留④）、级联"每分支单版本"断言。

## 7. 修订清单汇总（最小集）

| 级别 | 事项 | 动作 |
|---|---|---|
| 阻塞 | BLK-1 直接共享引用影响面 | final-plan §1 定版 refs_shared 持久化方案（或降级④为一期外），含 SharedDelete 守卫扩展 |
| 阻塞 | BLK-2 空草稿发布基底 | final-plan §1 定版"dependencies_dirty 发布以 active 快照+最新共享值+raw 重算"；守卫条件两处 |
| 条件 | NB-1 结构发布前向校验 | 回填 proposal-1 §4.3-G 条款，或明确降级并调 e2e |
| 条件 | NB-2~NB-9 | 按上表在实现与测试中落实 |

## 8. 最终判定

**PASS WITH CONDITIONS**——完成 BLK-1、BLK-2 两项澄清（写入 final-plan，无需重新评审）并回填 NB-1 后，即可启动开发；门禁与验收标准以 final-plan §3 + 本报告 §6 补充场景为准。

（说明：本报告为交叉验证交付物，按任务要求写入 dev_docs/field-interpolation/oracle-cross-review.md；除此之外未改动任何源码。）