# 最终实施规格：字符串字段引用装配（{field_name}）

> 依据：Oracle 评估选定 proposal-1（发布时物化派），并吸收 proposal-2/3/4/5 的可取点、完成 oracle-evaluation.md 的 A/B 类修订。本文件为交叉验证评审门禁对象。

## 1. 方案定版

- **解析时机**：发布/灰度发布/共享 Auto 级联时在状态机 apply 内确定性物化；快照存最终值；读路径（snapshot、/config 四格式、gRPC、SSE/watch、Admin、SDK、CLI、导出）零解析、零改动。
- **raw 模板旁路**：版本级稀疏模板层：`p/{p}/b/{b}/raw/{v}`、`p/{p}/b/{b}/gray-raw/{seq}`。随版本/灰度/回滚/转正/结构发布/裁剪/分支删除/项目删除/备份恢复完整生命周期维护，无顶层孤儿前缀。
- **模板宿主**：项目 string 类型 item（非 secret），以及绑定/直接引用的共享 string 项（按消费分支上下文解析）；int/float/bool/json/array/secret 字段本身不解析但非 secret 可被引用并转字符串。
- **引用语法与词法（B6）**：采用激活式扫描：字符串内不存在任何合法候选引用 token（`{key}` / `{group/key}`）时，整串按字面量（不处理转义、不报错）；存在至少一个候选 token 时整串严格解析：`{{`→`{`，`}}`→`}`，合法引用求值，空引用/未闭合/非法字符/嵌套报语法错误；单独 `}` 按字面量。旧数据（含 JSON/${var}/{{}}）在无候选 token 时 100% 原样；`{{literal}} {port}`→`{literal} 8080`；单独 `{{literal}}` 原样。
- **命名空间（B7 + 共享字段）**：
  - `{group/key}`：精确项目槽位（含 shared=true 绑定槽位）。
  - `{key}`：① 当前组同名槽位优先；② 否则全项目唯一同名槽位；③ 跨组多候选 → `ambiguous-ref`（不回落共享）；④ 无项目槽位 → 已发布共享库同名 key（直接共享引用）；⑤ 无 → `undefined-ref`。
  - 项目内引用与共享引用均大小写敏感；不支持跨项目字段引用（共享库是唯一跨项目通道）。secret 槽位/共享项一律禁止引用（`secret-ref`）。
- **转换表**：string 原样（其解析结果不再二次扫描）；int 十进制；float 有限值最短表示；bool true/false；json 紧凑规范 JSON；array 逗号连接；secret 拒绝。
- **错误与策略**：
  - 硬错误不受 Warn 降级：语法错误、secret 引用、环/自引用。
  - 普通错误：undefined-ref、ambiguous-ref、target unset、depth/ref 数/展开大小超限。Block（默认）→ HTTP 422 `ERR_PUBLISH_BLOCKED` + detail.errors 字符串数组（兼容）+ detail.diagnostics 结构化；Warn → 发布继续，错误项保留 raw 原文，warnings 随 apply 结果透传并进审计。
  - 草稿保存不拦截模板（允许暂存半成品）；发布/灰度/共享 Auto 是权威门禁；读取永不解析/不报错。
- **共享 string 模板（B8）**：保留 proposal-1 语义：共享 string 值可含模板，在消费分支上下文解析（绑定槽位或直接引用均按分支命名空间求值）；共享项自身不构成独立跨项目模板；共享发布 Auto 对受影响分支整分支重算并按分支去重为单版本，且同步刷新活跃灰度快照与 gray-raw；Manual 仅推进共享版本并标记受影响分支 `dependencies_dirty=true`（BranchState serde default 新字段），分支下次空草稿也可发布重算。共享草稿删除必须改 `delete_pending`，保证失败 abort 不丢草稿。
- **raw 键契约（B9）**：`raw_snapshot_key`/`gray_raw_key` 加入 keys.rs；`prune_versions` 同步删 raw/gray-raw；version_history 不受影响；rewrap 不涉及 raw（不含密文）；结构发布会把 gray-snap 序号前移时同步前移 gray-raw，并把 active raw 复制到新版本 raw。
- **回滚**：复制目标版本快照 + 目标 raw 层，不重新解析（历史保真）；后续级联/发布可用 raw 重算。
- **预览端点**：`POST /api/v1/projects/{p}/branches/{b}/preview`，管理会话鉴权，linearized_read 门控，按当前草稿+已发布共享物化返回 groups（secret 恒 ***，不提供 reveal）、errors/diagnostics、warnings；不写 draft_rev/版本/事件。PA 越权 403、无会话 401。
- **状态码与 warnings（A1/A3）**：publish_blocked 映射 HTTP 422（不是 409）；warnings 通过 StateMachine 瞬态 last_warnings + WriteAck/WriteOutcome 透传（serde default），修复 Warn 模式发布后重算垃圾告警问题。
- **契约**：proto 与 snapshot/Value 形状不变；storage schema 增量加 TemplateLayer 与新 BranchState 字段（仅增量，不顺手重构旧缺口）；openapi 增 preview 路径与 422/错误说明；check-contracts.sh 通过。
- **UI**：草稿页 string 字段帮助文案/引用助手/预览按钮，错误诊断展示；共享页说明共享 string 可含模板及依赖；结构页提示。最小侵入。
- **全量草稿（A4）**：e2e 与服务端语义遵循现有「草稿即完整值源」；脚本修改前先 GET branch_detail 合并草稿再 PUT，不用部分草稿假设。
- **确定性**：解析纯函数、BTree 确定性排序、不读墙钟/IO/cipher/请求；同一命令序列两个独立状态机 dump 字节相等。

## 2. 实施文件清单
- 新增 `server/crates/dsh-core/src/interpolate.rs`（激活式词法、命名空间、依赖图/环/深度/限额、类型转换、诊断、单测）
- `dsh-core`: `lib.rs` 导出；`keys.rs` raw/gray-raw keys；`state.rs` materialize_resolved/apply_publish/gray/rollback/shared cascade/structure/prune/preview + warnings/last_warnings/dependencies_dirty；`model.rs` TemplateLayer、BranchState.dependencies_dirty
- `dsh-raft`: WriteAck/WriteOutcome warnings 透传（serde default）
- `dsh-publish`: warnings 取自 write outcome；preview 服务方法
- `dsh-api`: preview handler/route；publish/gray/structure/shared 响应 warnings；openapi；Admin UI 辅助
- `schema/storage.v1.schema.json`、`api/openapi.v1.yaml`
- 文档：`docs/03-structure.md`、`docs/06-shared.md`、`docs/08-curl.md`、新增 `docs/10-interpolation.md`、`dev_docs/progress.md`
- 测试：core/interpolate 单测 + state 单测 + dsh-api 集成测试 + `scripts/interpolation-demo.sh`（含全量草稿合并、422/Block/Warn、共享 Auto/Manual、灰度刷新、回滚、四格式、gRPC/SSE、secret 明文+密文泄漏扫描、raw 键无孤儿、双状态机确定性）+ CI 接入

## 3. 门禁清单（开发完成验收）
1. cargo fmt --all -- --check
2. cargo clippy --all-targets --all-features -- -D warnings
3. cargo test --workspace
4. ./scripts/check-contracts.sh
5. bash scripts/interpolation-demo.sh（exit 0）
6. 文档与 progress 落档


## 4. 交叉验证门禁回填（BLK-1 / BLK-2 / NB-1 / NB-2）

- **BLK-1 直接共享引用影响面**：`TemplateLayer` 信封新增 `refs_shared: BTreeSet<String>`（解析成功时确定性地记录本分支所有模板实际引用到的已发布共享 key，含经绑定槽位/直接 bare fallback/嵌套共享模板间接引用）。共享 Auto 级联、Manual dirty 标记、SharedDelete 守卫、灰度刷新统一采用 `绑定 shared_usage ∪ refs_shared 扫描（active raw + gray raw）` 的影响面，绝不以裸名 token 扫描代替。Schema 增加 TemplateLayer.refs_shared（serde default 兼容旧数据）。
- **BLK-2 dependencies_dirty 空草稿发布**：发布守卫改为 `value_draft.is_empty() && !bindings_dirty && !dependencies_dirty` 才拒绝（普通发布与灰度发布两处）。当 `content_draft.is_empty() && dependencies_dirty`：以 active 快照 + active raw 层为基底，用最新已发布共享项（含绑定替换/直接共享解析）重算，绝不走「空草稿=空值集」路径；成功后清零 dependencies_dirty。实现为共用级联重算 helper。
- **NB-1 结构发布前向校验**：`apply_publish_structure` 对每分支用「新结构 + 当前 active 快照 + active raw 层 + 最新共享项」构建依赖图校验（仅校验，不改值）；Block 有错拒绝结构发布（422 publish_blocked），Warn 允许并透传 warnings。同时 active raw 过滤到新结构仍存在的 string 槽位后复制到新版本 raw 键；灰度序号前移时同步复制/前移 gray-raw。
- **NB-2 灰度刷新事件**：共享 Auto 级联重算活跃灰度快照后，除稳定版 SharedCascade 事件外补发一条 gray=true 事件（携带灰度 diff），让灰度客户端感知并重拉；下量/转正/结构前移保持既有契约。
- **NB-3 warnings 细节**：StateMachine::apply 入口清零 last_warnings；dev-single 路径在写锁内 apply 后取 warnings 再放锁；Raft store apply_entry 同步取 warnings 放入 WriteAck；WriteOutcome 透传到 PublishService；所有非发布命令 warnings 为空。
