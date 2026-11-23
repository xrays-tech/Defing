#!/usr/bin/env node
// 新建项目「从 .env 导入结构与值」（project-env-import）UI e2e
// 无头 Chrome CDP 驱动（node >= 18 内置 WebSocket / fetch，无外部依赖）。
// 用法: node scripts/ui-e2e-project-import-env.js
// 前置: 已构建 server/target/debug/defing（cargo build -p dsh-cli）
'use strict';
const { spawn, execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const crypto = require('node:crypto');

const ROOT = path.resolve(__dirname, '..');
const BIN = process.env.BIN || path.join(ROOT, 'server/target/debug/defing');
const PORT = 8399;              // 独立端口（避开 8383/8384/8396/8397/8398）
const CDP_PORT = 9335;          // 独立 CDP 端口
const BASE = `http://127.0.0.1:${PORT}`;
const ADMIN_PW = 'admin123';
const KEY = path.join(os.tmpdir(), 'dsh-ui-e2e-import.key');
const ENV_FILE = path.join(os.tmpdir(), 'dsh-ui-e2e-api.env');
const BAD_FILE = path.join(os.tmpdir(), 'dsh-ui-e2e-bad.env');
const BIG_FILE = path.join(os.tmpdir(), 'dsh-ui-e2e-big.env');
const UTF8_FILE = path.join(os.tmpdir(), 'dsh-ui-e2e-utf8.env');

let failures = 0;
function assert(cond, msg) {
  if (cond) console.log('  PASS ' + msg);
  else { failures++; console.error('  FAIL ' + msg); }
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function curl(args) {
  return execFileSync('curl', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
}

const ENV_TEXT = [
  '# demo env',
  'export REDIS_HOST=10.0.0.1',
  'PORT=6379',
  'WELCOME="hello world"',
  'PEM="-----BEGIN-----\nline1\nline2-----END-----"',
  'LEAD="\nhello"',
  'WS="   "',
  'NL="\n\n"',
  'PORT=6380',
  '',
].join('\n');

async function main() {
  let srv = null, chrome = null, ws = null;
  try {
    fs.writeFileSync(KEY, crypto.randomBytes(32));
    fs.writeFileSync(ENV_FILE, ENV_TEXT);
    fs.writeFileSync(BAD_FILE, 'BAD LINE\n');
    fs.writeFileSync(BIG_FILE, '# big\n' + 'A=' + 'x'.repeat(260 * 1024) + '\n');
    fs.writeFileSync(UTF8_FILE, Buffer.from([0x41, 0x3d, 0xff, 0x0a])); // A=\xff

    // ---- 0. 启动 dev-single ----
    srv = spawn(BIN, ['--dev-single', '--admin-password', ADMIN_PW, '--master-key-file', KEY,
      '--http-addr', `127.0.0.1:${PORT}`], { stdio: 'ignore' });
    let up = false;
    for (let i = 0; i < 40; i++) {
      try { if (curl(['-sf', `${BASE}/healthz`])) { up = true; break; } } catch (_) {}
      await sleep(500);
    }
    if (!up) { console.error('server start FAIL'); process.exit(1); }

    // ---- 1. 数据准备（管理面 API）----
    const TOKEN = JSON.parse(curl(['-sf', '-X', 'POST', `${BASE}/api/v1/login`, '-H', 'Content-Type: application/json',
      '-d', `{"password":"${ADMIN_PW}"}`])).token;
    const AUTH = ['-H', `Authorization: Bearer ${TOKEN}`];
    const J = (p) => JSON.parse(curl(['-sf', `${BASE}${p}`, ...AUTH]));
    // 预置一个项目，让「克隆结构」下拉出现（用于验证文件/克隆互斥）
    curl(['-sf', '-X', 'POST', `${BASE}/api/v1/projects`, ...AUTH,
      '-H', 'Content-Type: application/json', '-d', '{"name":"seed"}']);
    J('/api/v1/projects');

    // ---- 2. 无头 Chrome CDP ----
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-ui-e2e-import-'));
    chrome = spawn('google-chrome', ['--headless=new', '--no-sandbox', '--disable-gpu',
      `--remote-debugging-port=${CDP_PORT}`, `--user-data-dir=${profile}`, 'about:blank'], { stdio: 'ignore' });
    await sleep(2500);
    const targets = await (await fetch(`http://127.0.0.1:${CDP_PORT}/json`)).json();
    const page = targets.find((t) => t.type === 'page');
    ws = new WebSocket(page.webSocketDebuggerUrl);
    let id = 0; const pending = new Map();
    const send = (method, params = {}) => new Promise((res, rej) => {
      const mid = ++id; pending.set(mid, { res, rej });
      ws.send(JSON.stringify({ id: mid, method, params }));
    });
    ws.onmessage = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && pending.has(m.id)) { pending.get(m.id).res(m.result); pending.delete(m.id); }
    };
    await new Promise((r) => (ws.onopen = r));
    await send('Page.enable'); await send('Runtime.enable');
    const evalJs = async (expression) => {
      const r = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
      if (r.exceptionDetails) throw new Error('page eval: ' + JSON.stringify(r.exceptionDetails.exception?.description || r.exceptionDetails));
      return r.result.value;
    };
    const waitFor = async (expr, label, timeout = 8000) => {
      const t0 = Date.now();
      while (Date.now() - t0 < timeout) {
        const v = await evalJs(expr);
        if (v) return v;
        await sleep(250);
      }
      throw new Error('waitFor timeout: ' + label);
    };
    const waitActiveProject = (pid) => waitFor(
      `document.querySelector('#proj-chips .chip.active') && document.querySelector('#proj-chips .chip.active').dataset.id === '${pid}'`,
      `project ${pid} active`,
    );
    // CDP 文件上传：objectId → DOM.setFileInputFiles，再补发 change（部分 Chrome 版本不自动触发）
    const setFile = async (p) => {
      const r = await send('Runtime.evaluate', { expression: "document.getElementById('modal-file')" });
      assert(!!(r.result && r.result.objectId), 'file input objectId 可获取');
      await send('DOM.setFileInputFiles', { files: [p], objectId: r.result.objectId });
      await evalJs(`document.getElementById('modal-file').dispatchEvent(new Event('change', { bubbles: true }))`);
      await sleep(150);
      return evalJs(`document.getElementById('modal-file').files[0].name`);
    };

    await send('Page.navigate', { url: `${BASE}/admin` });
    await sleep(1500);
    await evalJs(`(async () => {
      document.getElementById('login-pw').value = '${ADMIN_PW}';
      document.querySelector('#login-form button[type="submit"]').click();
      await new Promise(r => setTimeout(r, 900));
      return true;
    })()`);
    await sleep(1200);

    // ---- 3. 正常导入 ----
    console.log('== 3.1 新建弹窗：文件选择 + 克隆互斥 ==');
    await evalJs(`document.querySelector('.proj-bar-actions [data-act="newProjectModal"]').click()`);
    await sleep(400);
    assert(await evalJs(`!document.getElementById('modal-file-field').classList.contains('hidden')`), '弹窗显示 .env 文件选择');
    assert(await evalJs(`!document.getElementById('modal-select-field').classList.contains('hidden')`), '克隆下拉可见（预置项目）');
    await evalJs(`(() => { const s = document.getElementById('modal-select'); s.value = 'seed'; s.dispatchEvent(new Event('change', { bubbles: true })); return true; })()`);
    assert(await evalJs(`document.getElementById('modal-select').value === 'seed'`), '克隆下拉已选中 seed');
    const fname = await setFile(ENV_FILE);
    assert(fname === 'dsh-ui-e2e-api.env', `文件已选择（实际 ${fname}）`);
    assert(await evalJs(`document.getElementById('modal-select').value === ''`), '选择文件后克隆下拉被清空');
    assert((await evalJs(`document.getElementById('modal-file-hint').textContent`)).includes('已选择'), 'hint 提示已选择文件');
    await evalJs(`document.getElementById('modal-input').value = 'env-demo'`);
    await evalJs(`document.getElementById('modal-ok').click()`);
    await waitActiveProject('env-demo');
    await waitFor(`document.querySelectorAll('#struct-groups .struct-group').length > 0`, 'structure rendered');

    console.log('== 3.2 结构页：default 组 / 键 / 全 string ==');
    const groups = await evalJs(`Array.from(document.querySelectorAll('#struct-groups .struct-group')).map(g => ({
      name: g.querySelector('.gname-in').value,
      keys: Array.from(g.querySelectorAll('[data-sf="ikey"]')).map(i => i.value),
      types: Array.from(g.querySelectorAll('select[data-act="structType"]')).map(s => s.value),
    }))`);
    console.log('  groups:', JSON.stringify(groups));
    assert(groups.length === 1 && groups[0].name === 'default', '单组 default');
    assert(JSON.stringify(groups[0].keys) === JSON.stringify(['REDIS_HOST', 'PORT', 'WELCOME', 'PEM', 'LEAD', 'WS', 'NL']), '键保序且完整');
    assert(groups[0].types.every((t) => t === 'string'), '全部类型 string');
    const toastText = await evalJs(`Array.from(document.querySelectorAll('.toast .toast-text')).map(t => t.textContent).join(' | ')`);
    assert(toastText.includes('导入') && toastText.includes('已发布 v1'), `成功 toast（实际 ${toastText}）`);
    assert(toastText.includes('告警'), '重复键告警 toast');

    console.log('== 3.3 草稿页三支同值 + 多行值 textarea ==');
    await evalJs(`document.querySelector('[data-act="switchPane"][data-pane="draft"]').click()`);
    await waitFor(`document.querySelector('#draft-groups .draft-in[data-k="PORT"]')`, 'draft rendered');
    const devVals = await evalJs(`({
      port: document.querySelector('.draft-in[data-k="PORT"]').value,
      welcome: document.querySelector('.draft-in[data-k="WELCOME"]').value,
      pemTag: document.querySelector('.draft-in[data-k="PEM"]').tagName,
      pem: document.querySelector('.draft-in[data-k="PEM"]').value,
      leadTag: document.querySelector('.draft-in[data-k="LEAD"]').tagName,
      lead: document.querySelector('.draft-in[data-k="LEAD"]').value,
      ws: document.querySelector('.draft-in[data-k="WS"]').value,
      nlTag: document.querySelector('.draft-in[data-k="NL"]').tagName,
      nl: document.querySelector('.draft-in[data-k="NL"]').value,
    })`);
    assert(devVals.port === '6380', `重复键后值生效（实际 ${devVals.port}）`);
    assert(devVals.welcome === 'hello world', '双引号值正确');
    assert(devVals.pemTag === 'TEXTAREA' && devVals.pem.includes('\n'), '多行值用 textarea 且保留换行');
    assert(devVals.leadTag === 'TEXTAREA' && devVals.lead === '\nhello', '首字符 LF 未被 HTML 解析吞掉');
    assert(devVals.ws === '   ', '纯空白 string 保留');
    assert(devVals.nlTag === 'TEXTAREA' && devVals.nl === '\n\n', '纯换行 string 保留');
    for (const b of ['test', 'prod']) {
      await evalJs(`(() => {
        const sel = document.getElementById('sel-branch');
        sel.value = '${b}'; sel.dispatchEvent(new Event('change', { bubbles: true }));
        return true;
      })()`);
      await sleep(500);
      const port = await evalJs(`document.querySelector('.draft-in[data-k="PORT"]').value`);
      assert(port === '6380', `${b} 分支同值（实际 ${port}）`);
    }

    console.log('== 3.4 多行值保存草稿不被压平 ==');
    await evalJs(`document.querySelector('[data-act="saveDraft"]').click()`);
    await sleep(900);
    const draft = J('/api/v1/projects/env-demo/branches/prod');
    const dvals = draft.draft.default;
    assert(dvals.PEM.value.str_value === devVals.pem, '保存草稿后 PEM 换行未丢失');
    assert(dvals.LEAD.value.str_value === '\nhello', '保存草稿后首字符 LF 未丢失');
    assert(dvals.WS.value.str_value === '   ', '保存草稿后纯空白 string 未被删除');
    assert(dvals.NL.value.str_value === '\n\n', '保存草稿后纯换行 string 未被删除');
    assert(draft.active_version === 1, '保存草稿不推进版本');

    console.log('== 3.5 非法文件：弹窗保持打开 + 行级错误 ==');
    await evalJs(`document.querySelector('.proj-bar-actions [data-act="newProjectModal"]').click()`);
    await sleep(300);
    await evalJs(`document.getElementById('modal-input').value = 'bad-env'`);
    await setFile(BAD_FILE);
    await evalJs(`document.getElementById('modal-ok').click()`);
    await sleep(800);
    const modalOpen = await evalJs(`!document.getElementById('modal-overlay').classList.contains('hidden')`);
    assert(modalOpen, '导入失败弹窗保持打开');
    assert(await evalJs(`!document.getElementById('modal-err').classList.contains('hidden')`), '#modal-err 可见');
    const errText = await evalJs(`document.getElementById('modal-err').textContent`);
    assert(errText.includes('第 1 行'), `错误含行号（实际 ${errText}）`);
    const hasBad = await evalJs(`Array.from(document.querySelectorAll('#proj-chips .chip')).some(c => c.dataset.id === 'bad-env')`);
    assert(!hasBad, '失败不创建项目');

    console.log('== 3.6 重名 409 文案 + 取消后克隆恢复可用 ==');
    await evalJs(`document.getElementById('modal-input').value = 'env-demo'`);
    await setFile(ENV_FILE);
    await evalJs(`document.getElementById('modal-ok').click()`);
    await sleep(800);
    const dupText = await evalJs(`document.getElementById('modal-err').textContent`);
    assert(dupText.includes('已存在') && dupText.includes('删除'), `409 文案（实际 ${dupText}）`);
    await evalJs(`document.getElementById('modal-cancel').click()`);
    await sleep(200);
    // 重开：file 已清空、克隆下拉可选
    await evalJs(`document.querySelector('.proj-bar-actions [data-act="newProjectModal"]').click()`);
    await sleep(200);
    assert(await evalJs(`document.getElementById('modal-file').value === ''`), '重开弹窗文件输入已清空');
    assert(await evalJs(`!document.getElementById('modal-select').disabled`), '克隆下拉未被禁用');
    const opts = await evalJs(`Array.from(document.getElementById('modal-select').options).map(o => o.value)`);
    assert(opts.includes('env-demo'), '克隆下拉可见已有项目');
    // 反向互斥：先选文件，再选克隆 → 文件被清空、hint 复位
    await setFile(ENV_FILE);
    assert(await evalJs(`document.getElementById('modal-file').files.length === 1`), '反向互斥前文件已选');
    await evalJs(`(() => { const s = document.getElementById('modal-select'); s.value = 'seed'; s.dispatchEvent(new Event('change', { bubbles: true })); return true; })()`);
    assert(await evalJs(`document.getElementById('modal-file').value === ''`), '选择克隆后文件被清空');
    assert(!(await evalJs(`document.getElementById('modal-file-hint').textContent`)).includes('已选择'), '选择克隆后 hint 复位');

    console.log('== 3.7 客户端文件大小拦截（260KiB） ==');
    await evalJs(`document.getElementById('modal-input').value = 'big-env'`);
    await setFile(BIG_FILE);
    await evalJs(`document.getElementById('modal-ok').click()`);
    await sleep(500);
    const bigText = await evalJs(`document.getElementById('modal-err').textContent`);
    assert(bigText.includes('256KiB'), `超限提示（实际 ${bigText}）`);
    await evalJs(`document.getElementById('modal-cancel').click()`);

    console.log('== 3.8 非法 UTF-8 文件：中文错误提示 ==');
    await evalJs(`document.querySelector('.proj-bar-actions [data-act="newProjectModal"]').click()`);
    await sleep(300);
    await evalJs(`document.getElementById('modal-input').value = 'utf8-env'`);
    await setFile(UTF8_FILE);
    await evalJs(`document.getElementById('modal-ok').click()`);
    await sleep(500);
    const u8Text = await evalJs(`document.getElementById('modal-err').textContent`);
    assert(u8Text.includes('UTF-8'), `UTF-8 错误提示（实际 ${u8Text}）`);
    await evalJs(`document.getElementById('modal-cancel').click()`);

    console.log('== 3.9 项目列表存在 env-demo ==');
    const chipOk = await evalJs(`Array.from(document.querySelectorAll('#proj-chips .chip')).some(c => c.dataset.id === 'env-demo')`);
    assert(chipOk, 'env-demo 项目存在');

    console.log(failures === 0 ? '\nALL PASS' : `\n${failures} FAILURE(S)`);
    process.exitCode = failures === 0 ? 0 : 1;
  } finally {
    try { ws && ws.close(); } catch (_) {}
    if (chrome) chrome.kill('SIGKILL');
    if (srv) srv.kill('SIGKILL');
    for (const f of [KEY, ENV_FILE, BAD_FILE, BIG_FILE, UTF8_FILE]) {
      try { fs.unlinkSync(f); } catch (_) {}
    }
  }
}

main().catch((e) => { console.error(e); process.exit(1); });
