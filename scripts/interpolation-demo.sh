#!/usr/bin/env bash
# 字段引用装配（{field_name}）端到端验收：发布时物化 + raw 旁路 + 共享级联/灰度/回滚/预览/四格式/watch/Warn/Manual/secret 防泄漏。
# 用法：bash scripts/interpolation-demo.sh（默认使用 server/target/debug/defing，可 BIN=... 覆盖）
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/server/target/debug/defing}
[ -x "$BIN" ] || { echo "missing binary: $BIN"; exit 1; }
exec python3 - "$BIN" "$ROOT" <<'PY'
import json, os, shutil, signal, subprocess, sys, tempfile, time, urllib.error, urllib.request

BIN, ROOT = sys.argv[1], sys.argv[2]
MASTER_KEY = os.path.join(ROOT, "server", "mk.key")

class Server:
    def __init__(self, port, extra=(), data_dir=None):
        self.port = port
        self.base = f"http://127.0.0.1:{port}"
        self.data_dir = data_dir or tempfile.mkdtemp(prefix="defing-interp-")
        self.log_path = os.path.join(self.data_dir, f"server-{port}.log")
        self.log = open(self.log_path, "w")
        cmd = [
            BIN, "--dev-single", "--admin-password", "admin123",
            "--master-key-file", MASTER_KEY,
            "--http-addr", f"127.0.0.1:{port}",
            "--grpc-addr", f"127.0.0.1:{port + 2}",
            "--data-dir", self.data_dir, *extra,
        ]
        self.proc = subprocess.Popen(cmd, stdout=self.log, stderr=subprocess.STDOUT)
        self.dev_token = ""
        deadline = time.time() + 15
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise AssertionError(f"server exited early: {self.read_log()}")
            try:
                with urllib.request.urlopen(self.base + "/healthz", timeout=1) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.2)
        else:
            raise AssertionError(f"server not healthy: {self.read_log()}")
        for _ in range(20):
            log_txt = self.read_log()
            for line in log_txt.splitlines():
                if "开发数据面 token = " in line:
                    self.dev_token = line.split("开发数据面 token = ", 1)[1].split("（", 1)[0].strip()
            if self.dev_token:
                break
            time.sleep(0.1)
        assert self.dev_token, "dev token not printed"
        self.admin = login(self.base, "admin123", None)

    def read_log(self):
        self.log.flush()
        with open(self.log_path, "r", errors="replace") as f:
            return f.read()

    def stop(self, keep=False):
        try:
            self.proc.terminate()
            self.proc.wait(timeout=5)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass
        self.log.close()
        if not keep:
            shutil.rmtree(self.data_dir, ignore_errors=True)

def call(base, method, path, body=None, token=None, headers=None, timeout=15):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", "Bearer " + token)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        resp = urllib.request.urlopen(req, timeout=timeout)
    except urllib.error.HTTPError as e:
        resp = e
    raw = resp.read().decode("utf-8", errors="replace")
    try:
        parsed = json.loads(raw)
    except Exception:
        parsed = raw
    return resp.status, parsed, raw

def login(base, password, username):
    body = {"password": password}
    if username:
        body["username"] = username
    code, data, raw = call(base, "POST", "/api/v1/login", body)
    assert code == 200, f"login failed {code}: {raw}"
    return data["token"]

def check(cond, msg):
    if not cond:
        raise AssertionError(msg)

def S(x): return {"type": "string", "str_value": x}
def I(x): return {"type": "int", "int_value": x}

def create_shared(base, admin, key, ty, value, secret=False):
    code, data, raw = call(base, "POST", "/api/v1/shared", {
        "key": key, "type": ty, "secret": secret, "value": value,
    }, admin)
    assert code == 200, f"shared draft {key}: {code} {raw}"
    return data

def publish_shared(base, admin, rid):
    code, data, raw = call(base, "POST", "/api/v1/shared/publish", {
        "comment": "shared publish", "request_id": rid,
    }, admin)
    assert code == 200, f"shared publish: {code} {raw}"
    return data

def reset_draft(base, admin, project, branch, values, bindings=None):
    code, detail, raw = call(base, "GET", f"/api/v1/projects/{project}/branches/{branch}", token=admin)
    assert code == 200, f"branch detail: {code} {raw}"
    deletes = []
    for g, items in (detail.get("draft") or {}).items():
        for k in items:
            deletes.append(f"{g}/{k}")
    updates = [
        {"group": g, "key": k, "value": v}
        for (g, k), v in values.items()
    ]
    body = {"updates": updates, "deletes": deletes}
    if bindings is not None:
        body["shared_bindings"] = bindings
    code, data, raw = call(base, "PUT", f"/api/v1/projects/{project}/branches/{branch}/draft", body, admin)
    assert code == 200, f"put draft: {code} {raw}"
    return data

def publish_branch(base, admin, project, branch, rid, expect=200):
    code, data, raw = call(base, "POST", f"/api/v1/projects/{project}/branches/{branch}/publish", {
        "comment": "publish", "request_id": rid,
    }, admin)
    assert code == expect, f"publish expect {expect} got {code}: {raw}"
    return code, data, raw

def snapshot(base, dev_token, project, branch, headers=None):
    code, data, raw = call(base, "GET", f"/v1/projects/{project}/branches/{branch}/snapshot", token=dev_token, headers=headers)
    assert code == 200, f"snapshot: {code} {raw}"
    return data, raw

def val(snap, g, k):
    v = snap["groups"][g][k]
    if "str_value" in v:
        return v["str_value"]
    if "int_value" in v:
        return v["int_value"]
    return v

print("== 启动 dev-single #1 (Block/Auto) ==")
srv = Server(8391)
base, admin, dt = srv.base, srv.admin, srv.dev_token
try:
    project = "interp-demo"
    code, data, raw = call(base, "POST", "/api/v1/projects", {"name": project}, admin)
    assert code == 200, f"create project: {code} {raw}"

    # 共享项：字符串、int、secret
    create_shared(base, admin, "BASE_URL", "string", S("https://shared.example.com"))
    create_shared(base, admin, "SHARED_PORT", "int", I(8443))
    create_shared(base, admin, "SECRET_X", "secret", S("supersecret-shared-abc123"), secret=True)
    publish_shared(base, admin, "sp-1")
    print("  shared published (BASE_URL / SHARED_PORT / SECRET_X)")

    # 结构：app 组 + 两个同名 host 组用于歧义测试
    groups = [
        {"name": "app", "items": [
            {"key": "base", "type": "string", "required": True, "shared": True},
            {"key": "port", "type": "int", "required": True},
            {"key": "path", "type": "string", "required": True},
            {"key": "url", "type": "string"},
            {"key": "direct", "type": "string"},
            {"key": "escaped", "type": "string"},
            {"key": "plain", "type": "string"},
            {"key": "escaped_only", "type": "string"},
            {"key": "password", "type": "secret", "secret": True},
            {"key": "secret_ref", "type": "string"},
            {"key": "amb", "type": "string"},
            {"key": "syntax", "type": "string"},
        ]},
        {"name": "net", "items": [{"key": "host", "type": "string"}]},
        {"name": "alt", "items": [{"key": "host", "type": "string"}]},
    ]
    code, data, raw = call(base, "PUT", f"/api/v1/projects/{project}/structure-draft", {
        "base_version": 1, "groups": groups,
    }, admin)
    assert code == 200, f"structure draft: {code} {raw}"
    code, data, raw = call(base, "POST", f"/api/v1/projects/{project}/structure-draft/publish", {
        "comment": "init", "request_id": "st-1",
    }, admin)
    assert code == 200, f"structure publish: {code} {raw}"
    print("  structure published")

    bindings = [{"group": "app", "key": "base", "shared_key": "BASE_URL"}]
    dev_values = {
        ("app", "port"): I(9000),
        ("app", "path"): S("api/v1"),
        ("app", "url"): S("{base}:{port}/{path}"),
        ("app", "direct"): S("{BASE_URL}:{SHARED_PORT}/{path}"),
        ("app", "escaped"): S("{{lit}}-{path}"),
        ("app", "plain"): S('{"a":1}'),
        ("app", "escaped_only"): S("{{literal}}"),
        ("app", "password"): S("local-secret-777"),
    }
    reset_draft(base, admin, project, "dev", dev_values, bindings)
    _, pub_dev, _ = publish_branch(base, admin, project, "dev", "dev-1")
    print("  dev published v", pub_dev["version"])

    snap, raw_snap = snapshot(base, dt, project, "dev")
    check(val(snap, "app", "url") == "https://shared.example.com:9000/api/v1", f"url={val(snap,'app','url')}")
    check(val(snap, "app", "direct") == "https://shared.example.com:8443/api/v1", f"direct={val(snap,'app','direct')}")
    check(val(snap, "app", "escaped") == "{lit}-api/v1", f"escaped={val(snap,'app','escaped')}")
    check(val(snap, "app", "plain") == '{"a":1}', f"plain={val(snap,'app','plain')}")
    check(val(snap, "app", "escaped_only") == "{{literal}}", f"escaped_only={val(snap,'app','escaped_only')}")
    check(snap["groups"]["app"]["password"] == "***", "secret snapshot must be masked")
    check("local-secret-777" not in raw_snap, "secret plaintext leaked in snapshot")
    check("supersecret-shared-abc123" not in raw_snap, "shared secret leaked in snapshot")

    # 管理面默认掩码；数据面 token /config 默认解密（reveal 语义）
    code, cfg_admin, raw_admin = call(base, "GET", f"/api/v1/projects/{project}/branches/dev/config", token=admin)
    check(code == 200 and "local-secret-777" not in raw_admin and "***" in raw_admin, "admin config mask")
    code, cfg_reveal, raw_reveal = call(base, "GET", f"/v1/projects/{project}/branches/dev/config?format=json", token=dt)
    check(code == 200 and "local-secret-777" in raw_reveal, "data token config reveal")
    check("supersecret-shared-abc123" not in raw_reveal, "unrelated shared secret not materialized")

    # 四格式渲染一致性
    for fmt in ["json", "yaml", "toml", "env"]:
        code, _, r = call(base, "GET", f"/v1/projects/{project}/branches/dev/config?format={fmt}", token=dt)
        check(code == 200 and "https://shared.example.com:9000/api/v1" in r, f"format {fmt} missing resolved url: {r[:300]}")
        if fmt == "env":
            check("URL=https://shared.example.com:9000/api/v1" in r, f"env key/value: {r}")

    # 预览端点：secret 掩码 + 诊断
    test_vals = {
        ("app", "port"): I(9000),
        ("app", "path"): S("t"),
        ("app", "url"): S("{base}:{port}/{path}"),
        ("app", "password"): S("test-secret-555"),
        ("app", "secret_ref"): S("{password}"),
    }
    reset_draft(base, admin, project, "test", test_vals, bindings)
    code, prev, raw_prev = call(base, "POST", f"/api/v1/projects/{project}/branches/test/preview", {}, admin)
    check(code == 200, f"preview status {code}: {raw_prev}")
    check(any("secret-ref" in e for e in prev["errors"]), f"preview should report secret-ref: {prev['errors']}")
    check("test-secret-555" not in raw_prev, "preview leaked secret plaintext")
    check(prev["groups"]["app"]["password"].get("masked") is True, "preview secret mask")
    code, data, raw_pub = publish_branch(base, admin, project, "test", "test-bad-secret", expect=422)
    check("ERR_PUBLISH_BLOCKED" in raw_pub and "secret-ref" in raw_pub, f"secret-ref publish block: {raw_pub}")
    check("test-secret-555" not in raw_pub, "error detail leaked secret plaintext")
    # 草稿仍在（Block 失败原子）
    code, detail, _ = call(base, "GET", f"/api/v1/projects/{project}/branches/test", token=admin)
    check("app" in (detail.get("draft") or {}) and "secret_ref" in detail["draft"]["app"], "draft lost after blocked publish")

    # 负例：环 / 未定义 / 歧义 / 语法（去掉 secret_ref）
    test_vals.pop(("app", "secret_ref"))
    cases = [
        ("cycle", {("app", "url"): S("{direct}"), ("app", "direct"): S("{url}")}, "cycle", 422),
        ("undefined", {("app", "amb"): S("{NOPE}")}, "undefined-ref", 422),
        ("ambiguous", {("app", "amb"): S("{host}")}, "ambiguous-ref", 422),
        ("syntax", {("app", "syntax"): S("{port} {bad")}, "syntax-error", 422),
    ]
    for name, over, code_str, status in cases:
        vals = dict(test_vals)
        vals.update(over)
        reset_draft(base, admin, project, "test", vals, bindings)
        code, data, raw = publish_branch(base, admin, project, "test", f"test-{name}", expect=status)
        check(code_str in raw, f"{name}: missing {code_str} in {raw}")
    print("  preview + negative publish gates OK")

    # 修正 test 分支并发布成功
    reset_draft(base, admin, project, "test", test_vals, bindings)
    publish_branch(base, admin, project, "test", "test-ok")
    check(val(snapshot(base, dt, project, "test")[0], "app", "url") == "https://shared.example.com:9000/t", "test branch resolved")

    # 灰度发布 dev（port=9001，规则 env=gray）
    reset_draft(base, admin, project, "dev", {**dev_values, ("app", "port"): I(9001)})
    code, gray_res, raw_gray = call(base, "POST", f"/api/v1/projects/{project}/branches/dev/gray-publish", {
        "rule": {"match_labels": [{"key": "env", "value": "gray"}]},
        "comment": "gray", "request_id": "gray-1",
    }, admin)
    assert code == 200, f"gray publish: {code} {raw_gray}"
    stable, _ = snapshot(base, dt, project, "dev")
    graysnap, _ = snapshot(base, dt, project, "dev", {"X-Dsh-Instance": "web-1", "X-Dsh-Labels": "env=gray"})
    check(val(stable, "app", "url") == "https://shared.example.com:9000/api/v1", f"stable before shared: {val(stable,'app','url')}")
    check(val(graysnap, "app", "url") == "https://shared.example.com:9001/api/v1" and graysnap.get("gray") is True, f"gray before shared: {val(graysnap,'app','url')}")

    # 共享更新：Auto 级联整分支单版本 + 同步刷新活跃灰度
    code, detail_before, _ = call(base, "GET", f"/api/v1/projects/{project}/branches/dev", token=admin)
    v_before_shared = detail_before["active_version"]
    create_shared(base, admin, "BASE_URL", "string", S("https://new.example.com"))
    sh_res = publish_shared(base, admin, "sp-2")
    affected_dev = [a for a in sh_res["affected"] if a["project"] == project and a["branch"] == "dev"]
    check(len(affected_dev) == 1, f"dev affected exactly once: {sh_res['affected']}")
    code, detail_after, _ = call(base, "GET", f"/api/v1/projects/{project}/branches/dev", token=admin)
    check(detail_after["active_version"] == v_before_shared + 1, f"dev cascade should bump exactly one version: {v_before_shared} -> {detail_after['active_version']}")
    stable2, _ = snapshot(base, dt, project, "dev")
    gray2, _ = snapshot(base, dt, project, "dev", {"X-Dsh-Instance": "web-1", "X-Dsh-Labels": "env=gray"})
    check(val(stable2, "app", "url") == "https://new.example.com:9000/api/v1", f"stable cascade url: {val(stable2,'app','url')}")
    check(val(stable2, "app", "direct") == "https://new.example.com:8443/api/v1", f"direct cascade: {val(stable2,'app','direct')}")
    check(val(gray2, "app", "url") == "https://new.example.com:9001/api/v1" and gray2.get("gray") is True, f"gray refreshed: {val(gray2,'app','url')}")
    code, data, raw = call(base, "DELETE", "/api/v1/shared/BASE_URL", token=admin)
    check(code == 409, f"shared delete should be blocked by bindings/templates: {code} {raw}")

    # 回滚到共享更新前的版本 + 再用 raw 模板发布
    code, data, raw = call(base, "POST", f"/api/v1/projects/{project}/branches/dev/rollback", {
        "to_version": v_before_shared, "comment": "rollback", "request_id": "rb-1",
    }, admin)
    assert code == 200, f"rollback: {code} {raw}"
    stable_rb, _ = snapshot(base, dt, project, "dev")
    check(val(stable_rb, "app", "url") == "https://shared.example.com:9000/api/v1", f"rollback url: {val(stable_rb,'app','url')}")
    reset_draft(base, admin, project, "dev", {**dev_values, ("app", "path"): S("api/v2")})
    _, pub_v2, _ = publish_branch(base, admin, project, "dev", "dev-after-rollback")
    snap_v2, _ = snapshot(base, dt, project, "dev")
    check(val(snap_v2, "app", "url") == "https://new.example.com:9000/api/v2", f"publish after rollback uses raw: {val(snap_v2,'app','url')}")

    # watch：变更 path 后事件 changes 携带重新装配的 url
    watch = subprocess.Popen(
        ["curl", "-sN", f"{base}/v1/projects/{project}/branches/dev/watch",
         "-H", "Authorization: Bearer " + dt],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
    )
    time.sleep(0.6)
    reset_draft(base, admin, project, "dev", {**dev_values, ("app", "path"): S("api/v3")})
    publish_branch(base, admin, project, "dev", "dev-watch")
    time.sleep(1.2)
    watch.terminate()
    try:
        watch_out = watch.communicate(timeout=3)[0]
    except Exception:
        watch.kill()
        watch_out = ""
    check("api/v3" in watch_out and '"key":"url"' in watch_out, f"watch event missing resolved url: {watch_out[:600]}")

    # admin snapshot：raw 层存在且不含 secret 明文/密文字段
    code, dump, raw_dump = call(base, "GET", "/api/v1/admin/snapshot", token=admin)
    assert code == 200, f"admin snapshot: {code}"
    raw_entries = [e for e in dump["entries"] if "/raw/" in e["key"] and e["key"].startswith(f"p/{project}/b/dev/")]
    check(len(raw_entries) > 0, "raw layer keys missing")
    joined = "\n".join(e["value"] for e in raw_entries)
    check("local-secret-777" not in joined and "test-secret-555" not in joined, "raw layer leaked secret plaintext")
    check("ciphertext" not in joined and "edek" not in joined, "raw layer leaked ciphertext fields")
    print("  shared auto cascade/gray/rollback/raw lifecycle/watch OK")

    # 重新加载持久化数据（同 data-dir 重启冒烟：raw 层持久化后可再次发布）
    keep_dir = srv.data_dir
    srv.stop(keep=True)
    srv = Server(8391, data_dir=keep_dir)
    base, admin, dt = srv.base, srv.admin, srv.dev_token
    snap_restart, _ = snapshot(base, dt, project, "dev")
    check(val(snap_restart, "app", "url") == "https://new.example.com:9000/api/v3", f"restart url: {val(snap_restart,'app','url')}")
    reset_draft(base, admin, project, "dev", {**dev_values, ("app", "path"): S("api/v4")})
    publish_branch(base, admin, project, "dev", "dev-restart")
    snap_v4, _ = snapshot(base, dt, project, "dev")
    check(val(snap_v4, "app", "url") == "https://new.example.com:9000/api/v4", f"restart raw publish: {val(snap_v4,'app','url')}")
    srv.stop()
    print("  restart/persistence OK")
finally:
    try:
        srv.stop()
    except Exception:
        pass

print("== 启动 dev-single #2 (Manual + Warn) ==")
srv2 = Server(8392, extra=("--shared-cascade", "manual", "--publish-policy", "warn"))
try:
    base, admin, dt = srv2.base, srv2.admin, srv2.dev_token
    p2 = "manual-demo"
    code, data, raw = call(base, "POST", "/api/v1/projects", {"name": p2}, admin)
    assert code == 200, f"create project2: {code} {raw}"
    create_shared(base, admin, "S", "string", S("one"))
    publish_shared(base, admin, "msp-1")
    groups2 = [{"name": "app", "items": [
        {"key": "t", "type": "string", "required": True},
        {"key": "bad", "type": "string"},
    ]}]
    code, data, raw = call(base, "PUT", f"/api/v1/projects/{p2}/structure-draft", {"base_version": 1, "groups": groups2}, admin)
    assert code == 200, f"structure2: {code} {raw}"
    code, data, raw = call(base, "POST", f"/api/v1/projects/{p2}/structure-draft/publish", {"comment": "init", "request_id": "s-1"}, admin)
    assert code == 200, f"structure publish2: {code} {raw}"

    reset_draft(base, admin, p2, "dev", {("app", "t"): S("{S} value")})
    _, pub1, _ = publish_branch(base, admin, p2, "dev", "m-dev-1")
    v1 = pub1["version"]
    check(val(snapshot(base, dt, p2, "dev")[0], "app", "t") == "one value", "manual initial")
    create_shared(base, admin, "S", "string", S("two"))
    sh2 = publish_shared(base, admin, "msp-2")
    check(sh2["affected"] == [], f"manual should not cascade versions: {sh2['affected']}")
    code, detail, _ = call(base, "GET", f"/api/v1/projects/{p2}/branches/dev", token=admin)
    check(detail["active_version"] == v1, "manual active_version unchanged")
    # Manual：空草稿再次发布也应重算（dependencies_dirty）
    code, pub2, raw = publish_branch(base, admin, p2, "dev", "m-dev-2")
    check(pub2["version"] == v1 + 1, f"manual empty-draft publish version: {raw}")
    check(val(snapshot(base, dt, p2, "dev")[0], "app", "t") == "two value", "manual recompute on next publish")

    # Warn：普通模板错误降级为告警并保留 raw 原文
    reset_draft(base, admin, p2, "dev", {("app", "t"): S("{NOPE}")})
    code, pubw, raw = publish_branch(base, admin, p2, "dev", "m-dev-warn")
    check(any("undefined-ref" in w for w in pubw.get("warnings", [])), f"warn warnings missing: {raw}")
    check(val(snapshot(base, dt, p2, "dev")[0], "app", "t") == "{NOPE}", "warn keeps raw literal")
    # Warn 不降级硬错误：环仍 422
    reset_draft(base, admin, p2, "dev", {("app", "t"): S("{bad}"), ("app", "bad"): S("{t}")})
    code, data, raw = publish_branch(base, admin, p2, "dev", "m-dev-hard", expect=422)
    check("cycle" in raw, f"warn must not downgrade cycle: {raw}")
    print("  manual + warn policy OK")
finally:
    try:
        srv2.stop()
    except Exception:
        pass

print("ALL INTERPOLATION DEMO OK")

PY
