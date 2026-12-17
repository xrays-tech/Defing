# 需求：字符串字段引用装配（{field_name}）

## 用户原始需求
凡是字符串类型填写的字段，都可以用 {field_name} 的形式引用其他字段（项目内）以及共享字段的值，比如 http://{BASE_URL}:{PORT}/{PATH} 这种形式，这样发布后，在输出具体配置的地方，自动引用最新的值装配出结果。

## 工作流要求
- 本轮只产出**设计方案**，不要改源码。
- 5 份方案并行独立生成，随后由 oracle 评估选最优、交叉评审过门禁后才进入开发。
- 每份方案必须包含**完整的 e2e 测试预案**（可执行命令/脚本、断言、边界用例）。

## 代码库关键事实（供快速定位，自行继续阅读）
- 仓库根 /home/alex/Projects/Defing；Rust 服务在 server/；workspace 见 server/Cargo.toml。
- 配置模型：项目 → 分支 → 分组 → item；结构（Structure/GroupDef/ItemDef）项目级，值按分支；价值类型 String/Int/Float/Bool/Json/Array/Secret。
  - server/crates/dsh-core/src/model.rs
  - 值校验 server/crates/dsh-core/src/validator.rs
  - 状态机与发布物化 server/crates/dsh-core/src/state.rs（重点 materialize_resolved、apply_publish、apply_gray_publish、apply_rollback、apply_shared_publish、cascade_to_branch、snapshot_of/get_config/get_config_resolved、apply_draft_update、apply_publish_structure）
  - 命令定义 server/crates/dsh-core/src/command.rs
  - 发布编排 server/crates/dsh-publish/src/lib.rs
  - 多格式渲染 server/crates/dsh-render/src/lib.rs
  - HTTP/API server/crates/dsh-api/src/lib.rs（render_config 约 3078 行；snapshot；project_detail；update_draft；publish；shared 端点）
  - gRPC 数据面 server/crates/dsh-api/src/grpc.rs（secret 掩码 ***）
  - Admin UI server/crates/dsh-api/admin/{app.js,index.html,styles.css}
- 共享库：集群级扁平 SharedItem（key/ty/secret/required/value/version），规则为各分支 shared_bindings 绑定共享项；共享发布 Auto 模式级联（cascade_to_branch）并产生 SharedCascade 版本；Manual 模式下次发布物化。
- 现有语义：secret 在快照存密文；/snapshot、gRPC 恒掩码 ***；/config 对数据面 token 默认解密，管理面 reveal=true 解密并审计；草稿发布时物化进不可变版本（snapshot 存 full 或 diff，checkpoint 每 100 版）；灰度快照；回滚；SDK（TS/Go/Python）与 HTTP/SSE。
- 契约文件：proto/config.v1.proto、api/openapi.v1.yaml、schema/storage.v1.schema.json；scripts/check-contracts.sh 校验。
- CI：fmt、clippy -D warnings、cargo test --workspace、contracts、SDK 契约、e2e 脚本（scripts/*.sh，含 dev-single-demo.sh、gray-demo.sh、seed-demo.sh 等）。
- 现有文档：README.md、docs/03-structure.md、docs/06-shared.md、docs/08-curl.md、dev_docs/progress.md。

## 方案必须明确回答的设计问题
1. 语法与作用域：哪些字段参与（仅 string 类型？string 共享项？secret/json/array？）；引用命名空间（组内/跨组同名、共享字段同名、项目内字段名冲突）；{...} 转义/字面量；边界格式（{{}}、未闭合、空引用、大小写）。
2. 解析时机与“最新值”语义：发布时固化 vs 读取/输出时动态装配 vs 混合；草稿/预览、已发布版本、历史版本、rollback、灰度、共享项更新 Auto/Manual 级联、跨项目字段引用的含义（需求只说项目内 + 共享字段）；如何保证“输出具体配置的地方”全部一致（HTTP snapshot、/config 各格式、gRPC、SSE/watch、Admin 预览、SDK、CLI/导出）。
3. 引用目标值类型转换：int/float/bool/json/array/secret 被引用时如何转字符串；secret 引用的安全与掩码/解密策略（严禁明文泄漏到无权限输出/日志/审计）。
4. 图算法与健壮性：嵌套引用、多跳、环、自引用、悬空引用、类型/长度超限、深度/输出大小限制、确定性排序、发布拦截策略（Block/Warn）；校验应放在哪里（结构发布？草稿保存？发布？读取兜底？）。
5. 演进与兼容：旧数据/旧版本快照兼容、schema/proto/openapi 变更是否需要、UI 交互、性能与存储影响、集群/Raft apply 确定性（不能在 apply 里读墙钟/请求，需注意状态机可复现）。
6. 完整 e2e 测试预案：测试分层（core 单测、API 集成、UI、SDK、shell e2e），列出具体场景/输入/期望输出、命令、如何断言全部输出入口与边界，以及 CI 门禁。

## 交付
- 写入 dev_docs/field-interpolation/proposal-<N>.md（N 为本子任务指定编号）
- 中文，工程可落地，包含文件级改动清单、接口/数据形状、边界规则表、风险与工作量预估、完整 e2e 测试预案。
- 完成后返回 3-5 行摘要（方案名、核心取舍、建议 e2e 脚本名、主要风险）。

## 本轮分工镜头（必须体现你的独立视角，但方案必须覆盖完整需求）
- proposal-1：发布时物化派（快照固化解析结果，重点解决共享级联/回滚一致性）
- proposal-2：读取/输出时解析派（快照存原始模板，重点解决“最新值”实时性）
- proposal-3：混合派（发布校验 + 统一解析核心层 + 输出端按需解析，重点解决依赖图与缓存）
- proposal-4：共享字段与最小侵入派（重点梳理共享项可引用性、绑定/级联与 UI）
- proposal-5：强校验/依赖图/可测试性派（重点环检测、安全 secret 传播、完整 e2e 门禁）
