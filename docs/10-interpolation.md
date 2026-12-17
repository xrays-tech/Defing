---
layout: default
title: 10 字段引用装配（{field_name}）
prev: {title: 09 管理员与审计, url: /09-admin/}
---
# 10 字段引用装配（{field_name}）

**凡是 string 类型的字段值**（项目分支字段，以及绑定/引用的共享 string 值）都可以写 `{field_name}` 引用其他字段或共享项，发布时由服务端自动装配成最终字符串。例如：

```text
url    = http://{BASE_URL}:{PORT}/{PATH}
direct = {BASE_URL}:{SHARED_PORT}/{path}
```

发布后，所有输出入口（snapshot、/config 四格式、gRPC、SSE watch、Admin UI、SDK、CLI/导出）读取的都是**同一份已装配好的快照**，无需各端自行解析。

## 10.1 语法与引用规则

| 写法 | 目标 | 说明 |
|---|---|---|
| `{key}` | 当前组同名 item 优先；否则全项目唯一同名 item；否则已发布共享库同名 key | 跨组多候选时报 `ambiguous-ref`，请改用 `{group/key}`；项目槽位优先于共享项 |
| `{group/key}` | 指定项目分组项（含 `shared=true` 绑定槽位） | `/` 不能出现在 key/group 中，无歧义 |
| `{shared_key}` | 无项目同名槽位时回落已发布共享库直接引用 | 共享草稿不参与解析，只读已发布值 |
| `{{...}}` / `}}?` | 转义：在含合法引用的模板串里 `{{`→`{`、`}}`→`}` | 例：`{{lit}}-{path}` → `{lit}-api` |
| `{"a":1}` / `${var}` / `{{literal}}` | 字面量原样保留 | **激活式词法**：整串不含任何合法候选引用 token 时，不处理转义、不报错 |

- 名字大小写敏感；合法字符与 key 一致：`[A-Za-z0-9._-]`。
- 被引用值类型转换：string 原样、int 十进制、float 最短有限表示、bool `true/false`、json 紧凑 JSON、array 逗号连接。
- **secret 字段与 secret 共享项永远不可被引用**（发布直接拒绝 `secret-ref`），不会把明文拼进普通字符串绕过掩码/审计。
- 不支持跨项目字段引用；共享库是唯一跨项目通道。目标存在但未设值视为未定义引用。

## 10.2 解析时机与“最新值”语义

- **发布时物化**：`Publish` / 灰度发布 / 共享 Auto 级联在状态机内确定性解析，快照存最终值；历史版本不可变。
- 修改被引用字段后，**重新发布**（或共享 Auto 级联）会生成新版本并自动更新所有依赖字段；旧版本读取保持发布时结果。
- 共享项更新：
  - Auto（默认）：自动级联所有绑定/模板直接引用它的分支，**每分支只推进一个版本**；活跃灰度快照同步刷新。
  - Manual：不立即推进分支版本，受影响分支标记待重算；下次发布（即使空草稿）会用最新共享值重算。
- 回滚复制目标版本快照与 raw 模板层，恢复当时输出；之后可再次发布/级联重算。
- 结构发布会校验现有引用；删除/改类型导致悬空会按 Block/Warn 策略处理。

## 10.3 校验与策略

| 错误码 | 类别 | Block | Warn |
|---|---|---|---|
| `syntax-error` / `secret-ref` / `cycle` | 硬错误 | 422 拒绝 | **仍拒绝**（不可降级） |
| `undefined-ref` / `ambiguous-ref` / `too-deep` / `too-many-refs` / `expanded-too-large` / `expansion-budget-exceeded` | 普通错误 | 422 拒绝，detail.errors + detail.diagnostics | 继续发布，错误项保留原始模板文本并返回 warnings |

- 限制：引用深度 ≤16、单值引用数 ≤256、单值展开 ≤64KiB、单分支展开总预算 ≤4MiB。
- 草稿保存不拦截半成品；发布/灰度/共享发布是权威门禁；读取路径永不再解析，不会 500。

## 10.4 草稿预览与 Admin UI

- 草稿页新增「预览装配」按钮（`POST /api/v1/projects/{p}/branches/{b}/preview`）：按当前草稿 + 最新已发布共享项试算，返回 groups（secret 恒 `***`）、errors、warnings、diagnostics；不写草稿修订号/版本/事件。
- 共享库 string 值可含 `{field}` 模板：在引用它的分支上下文解析（同一共享模板在不同项目/分支可得到不同结果）。

## 10.5 示例

```bash
# 结构：url string / BASE_URL shared 绑定（或直接引用共享库 BASE_URL）/ PORT int / PATH string
# 草稿：url = http://{BASE_URL}:{PORT}/{PATH}
# 发布后读取：
curl -s "http://<host>:8384/v1/projects/app/branches/dev/config?format=json" \
  -H "Authorization: Bearer <项目访问令牌>"
```

输出中 `url` 已是装配后的最新结果；修改 `PORT` 并重新发布（或共享更新 Auto 级联）后再次读取即可得到新值。

## 下一步

- [03 结构配置与共享引用]({{ site.baseurl }}/03-structure/)
- [06 共享库]({{ site.baseurl }}/06-shared/)
- [08 构建脚本取值]({{ site.baseurl }}/08-curl/)
