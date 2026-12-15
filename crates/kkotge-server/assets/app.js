// kkotge 웹 UI. 빌드 단계 없는 순수 JS. 모델·도구 출력은 신뢰할 수 없으므로 innerHTML 을 쓰지 않고
// 항상 textContent 로 DOM 을 만든다.
"use strict";

const $ = (s) => document.querySelector(s);
const el = (tag, cls, text) => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};

const state = {
  id: null, // 현재 세션
  es: null, // EventSource
  running: false,
  cur: null, // 지금 스트리밍 중인 assistant 블록
  tools: new Map(), // tool_call_id → details 요소
  lastDelegate: null,
  skills: [],
  hintIndex: 0,
};

async function api(path, opts = {}) {
  const init = { ...opts, headers: { ...(opts.headers || {}) } };
  if (init.method && init.method !== "GET") {
    init.headers["X-Kkotge"] = "1";
    if (init.body !== undefined) init.headers["Content-Type"] = "application/json";
  }
  const r = await fetch(path, init);
  const body = r.headers.get("content-type")?.includes("json") ? await r.json() : null;
  if (!r.ok) throw new Error(body?.error || `${r.status} ${r.statusText}`);
  return body;
}

// ---- 가벼운 마크다운: 코드 블록, 인라인 코드, 굵게, 제목. 나머지는 줄바꿈 유지한 문단 ----
function inline(parent, text) {
  const re = /(`[^`\n]+`|\*\*[^*\n]+\*\*)/g;
  let last = 0;
  for (const m of text.matchAll(re)) {
    if (m.index > last) parent.append(text.slice(last, m.index));
    const t = m[0];
    if (t.startsWith("`")) parent.append(el("code", null, t.slice(1, -1)));
    else parent.append(el("strong", null, t.slice(2, -2)));
    last = m.index + t.length;
  }
  if (last < text.length) parent.append(text.slice(last));
}

function renderMarkdown(container, text) {
  container.replaceChildren();
  const parts = text.split(/^```[^\n]*\n?/m);
  parts.forEach((part, i) => {
    if (i % 2 === 1) {
      const pre = el("pre");
      pre.append(el("code", null, part.replace(/\n$/, "")));
      container.append(pre);
      return;
    }
    for (const block of part.split(/\n{2,}/)) {
      if (!block.trim()) continue;
      let para = [];
      let list = null;
      const flushPara = () => {
        if (!para.length) return;
        const p = el("p");
        inline(p, para.join("\n"));
        container.append(p);
        para = [];
      };
      for (const line of block.split("\n")) {
        const h = line.match(/^(#{1,3})\s+(.*)$/);
        const li = line.match(/^\s*(?:[-*]|\d+[.)])\s+(.*)$/);
        if (h) {
          flushPara();
          list = null;
          const e = el(`h${h[1].length}`);
          inline(e, h[2]);
          container.append(e);
        } else if (li) {
          flushPara();
          if (!list) {
            list = el(/^\s*\d/.test(line) ? "ol" : "ul");
            container.append(list);
          }
          const item = el("li");
          inline(item, li[1]);
          list.append(item);
        } else {
          list = null;
          para.push(line);
        }
      }
      flushPara();
    }
  });
}

// ---- 화면 조각 ----
function log() {
  return $("#log");
}
function scrollDown(force) {
  const l = log();
  if (force || l.scrollHeight - l.scrollTop - l.clientHeight < 160) l.scrollTop = l.scrollHeight;
}
function clearLog() {
  log().replaceChildren();
  state.cur = null;
  state.tools.clear();
  state.lastDelegate = null;
}
function showEmpty() {
  const e = el("div", "empty");
  e.append(el("p", null, "무엇을 도와드릴까요?"));
  const p = el("p", "dim", "파일을 읽고 고치고, 명령을 실행하고, 웹과 문서를 찾습니다. /스킬이름 으로 스킬을 실행합니다.");
  e.append(p);
  log().append(e);
}
function dropEmpty() {
  log().querySelector(".empty")?.remove();
}

function addUser(text) {
  dropEmpty();
  // 스킬 실행 메시지는 첫 줄만 보여 준다.
  const m = text.match(/^사용자가 `([^`]+)` 스킬을 실행했습니다/);
  const shown = m ? `/${m[1]} ${(text.split("\n요청: ").pop() || "").trim()}` : text;
  log().append(el("div", "msg user", shown));
  state.cur = null;
}

function assistantBlock() {
  if (!state.cur) {
    dropEmpty();
    const wrap = el("div", "msg assistant");
    log().append(wrap);
    state.cur = { wrap, text: null, raw: "", reasoning: null };
  }
  return state.cur;
}

function appendText(t) {
  const b = assistantBlock();
  if (!b.text) {
    b.text = el("div", "text");
    b.raw = "";
    b.wrap.append(b.text);
  }
  b.raw += t;
  renderMarkdown(b.text, b.raw);
}

function appendReasoning(t) {
  const b = assistantBlock();
  if (!b.reasoning) {
    b.reasoning = el("div", "reasoning");
    b.wrap.append(b.reasoning);
  }
  b.reasoning.textContent += t;
}

function toolElement(id, name, summary) {
  const b = assistantBlock();
  b.text = null; // 도구 뒤의 글은 새 문단
  b.reasoning = null;
  const d = el("details", "tool");
  const s = el("summary");
  s.append(el("span", "name", name), el("span", "args", summary || ""), el("span", "state", "…"));
  d.append(s, el("div", "body"));
  b.wrap.append(d);
  state.tools.set(id, d);
  if (name === "delegate_task") state.lastDelegate = d;
  return d;
}

function finishTool(id, ok, text, elapsed) {
  const d = state.tools.get(id);
  if (!d) return;
  d.classList.add(ok ? "ok" : "err");
  d.querySelector(".state").textContent = (ok ? "✓" : "✗") + (elapsed !== undefined ? ` ${elapsed}ms` : "");
  if (text) {
    const pre = el("pre", null, text);
    d.querySelector(".body").append(pre);
  }
}

function notice(text, cls = "notice") {
  dropEmpty();
  log().append(el("div", cls, text));
  state.cur = null; // 다음 글은 알림 아래 새 블록으로
}

function approvalCard(ev) {
  if (document.getElementById(`approval-${ev.id}`)) return;
  dropEmpty();
  const card = el("div", "approval");
  card.id = `approval-${ev.id}`;
  card.append(el("div", "head", `⚠ 승인 필요: ${ev.tool}`));
  card.append(el("pre", null, ev.detail));
  card.append(el("div", "dim", `이유: ${ev.reason}`));
  const actions = el("div", "actions");
  const btn = (label, decision, cls) => {
    const b = el("button", cls, label);
    b.type = "button";
    b.onclick = async () => {
      actions.querySelectorAll("button").forEach((x) => (x.disabled = true));
      try {
        await api(`/api/sessions/${state.id}/approvals/${ev.id}`, { method: "POST", body: JSON.stringify({ decision }) });
      } catch (e) {
        resolveCard(ev.id, `처리 실패: ${e.message}`);
      }
    };
    return b;
  };
  actions.append(btn("한 번 허용", "once", "primary"), btn("이 세션 동안 허용", "session"), btn("거부", "deny", "danger"));
  card.append(actions);
  // 진행 중인 턴이면 그 도구 호출 바로 아래에 둔다 (뒤따르는 글이 카드 위로 올라가지 않게).
  const b = state.cur;
  (b ? b.wrap : log()).append(card);
  if (b) {
    b.text = null;
    b.reasoning = null;
  }
  scrollDown(true);
}

function resolveCard(id, text) {
  const card = document.getElementById(`approval-${id}`);
  if (!card) return;
  card.classList.add("done");
  card.append(el("div", "dim", text));
}

const DECISION = { once: "한 번 허용함", session: "이 세션 동안 허용함", deny: "거부함" };
const OUTCOME = {
  completed: "",
  interrupted: "중단됨",
  budget_exhausted: "모델 호출 한도에 닿아 멈춤. 계속하려면 메시지를 보내세요",
  refused: "모델이 거절함",
  error: "오류",
};

function fmtUsage(u) {
  if (!u) return "";
  return `입력 ${u.input.toLocaleString()} (캐시 읽기 ${u.cache_read.toLocaleString()}) · 출력 ${u.output.toLocaleString()}`;
}

function setRunning(r) {
  state.running = r;
  $("#send").hidden = r;
  $("#stop").hidden = !r;
  $("#status").textContent = r ? "응답 중…" : "";
}

// ---- 이력 ----
function renderHistory(messages) {
  clearLog();
  if (!messages.length) showEmpty();
  for (const m of messages) {
    if (m.role === "user") addUser(m.text);
    else if (m.role === "assistant") {
      if (m.reasoning) appendReasoning(m.reasoning);
      if (m.text) appendText(m.text);
      for (const c of m.tool_calls) {
        // 실시간 표시와 비슷하게: 인자 값만 이어 붙인다.
        let summary = c.arguments;
        try {
          const a = JSON.parse(c.arguments || "{}");
          summary = Object.values(a)
            .map((v) => (typeof v === "string" ? v : JSON.stringify(v)))
            .join(" ")
            .replace(/\s+/g, " ");
        } catch {}
        toolElement(c.id, c.name, summary.slice(0, 200));
      }
      if (!m.tool_calls.length) state.cur = null;
    } else if (m.role === "tool") {
      finishTool(m.tool_call_id, !m.is_error, m.text);
    }
  }
  state.cur = null;
  scrollDown(true);
}

// ---- 이벤트 ----
function onEvent(ev) {
  switch (ev.type) {
    case "hello":
      setRunning(ev.running);
      break;
    case "turn_start":
      setRunning(true);
      if ($("#title").textContent === "새 대화") $("#title").textContent = ev.text.split("\n")[0].slice(0, 80);
      addUser(ev.text);
      scrollDown(true);
      break;
    case "text":
      appendText(ev.text);
      break;
    case "reasoning":
      appendReasoning(ev.text);
      break;
    case "model_call_end":
      if (state.cur) {
        state.cur.text = null;
        state.cur.reasoning = null;
      }
      break;
    case "tool_start":
      toolElement(ev.id, ev.name, ev.summary);
      break;
    case "tool_end":
      finishTool(ev.id, ev.ok, ev.ok ? "" : ev.preview, ev.elapsed_ms);
      // 성공한 결과 전문은 이력에서 받는다 (스트림에는 미리보기만 옴).
      if (ev.ok && ev.preview) {
        const d = state.tools.get(ev.id);
        d?.querySelector(".body").append(el("pre", null, ev.preview));
      }
      break;
    case "subagent": {
      const target = state.lastDelegate || assistantBlock().wrap;
      target.append(el("div", "sub", `↳ [${ev.task}] ${ev.text.split("\n")[0]}`));
      break;
    }
    case "notice":
      notice(`! ${ev.text}`);
      break;
    case "approval":
      approvalCard(ev);
      break;
    case "approval_resolved":
      resolveCard(ev.id, ev.timeout ? "시간이 지나 거부됨" : DECISION[ev.decision] || ev.decision);
      break;
    case "turn_end": {
      setRunning(false);
      state.cur = null;
      const why = ev.outcome === "error" ? `오류: ${ev.error}` : OUTCOME[ev.outcome];
      if (why) notice(why, ev.outcome === "error" ? "notice error" : "notice");
      $("#usage").textContent = fmtUsage(ev.usage);
      loadSessions();
      break;
    }
    case "lagged":
      openSession(state.id, true);
      return;
  }
  scrollDown();
}

// 구독이 서버에 닿으면(hello) 풀리는 promise 를 돌려준다. 새 세션은 이걸 기다린 뒤 메시지를 보내야
// 첫 이벤트를 놓치지 않는다.
function subscribe(id) {
  state.es?.close();
  const es = new EventSource(`/api/sessions/${id}/events`);
  let ready;
  const readyP = new Promise((r) => (ready = r));
  es.onmessage = (m) => {
    if (state.id !== id) return;
    try {
      const ev = JSON.parse(m.data);
      if (ev.type === "hello") ready();
      onEvent(ev);
    } catch (e) {
      console.error(e);
    }
  };
  es.onerror = () => {
    $("#status").textContent = state.running ? "연결 끊김, 다시 연결 중…" : "";
  };
  state.es = es;
  return readyP;
}

// ---- 세션 ----
function relTime(s) {
  const t = new Date(s.replace(" ", "T") + (s.endsWith("Z") ? "" : "Z"));
  if (isNaN(t)) return s;
  const d = (Date.now() - t) / 1000;
  if (d < 60) return "방금";
  if (d < 3600) return `${Math.floor(d / 60)}분 전`;
  if (d < 86400) return `${Math.floor(d / 3600)}시간 전`;
  return t.toLocaleDateString();
}

async function loadSessions() {
  let list = [];
  try {
    list = await api("/api/sessions");
  } catch (e) {
    $("#sessions").replaceChildren(el("div", "dim error", e.message));
    return;
  }
  const nav = $("#sessions");
  nav.replaceChildren();
  for (const s of list) {
    const a = el("a");
    a.href = `#${s.id}`;
    if (s.id === state.id) a.classList.add("active");
    if (s.running) a.classList.add("running");
    a.append(s.title || "(제목 없음)");
    a.append(el("span", "when", `${relTime(s.updated_at)} · ${s.model}`));
    nav.append(a);
  }
}

async function openSession(id, keepScroll) {
  state.id = id;
  document.body.classList.remove("side-open");
  try {
    const s = await api(`/api/sessions/${id}`);
    renderHistory(s.messages);
    setRunning(s.running);
    $("#usage").textContent = fmtUsage(s.usage);
    const first = s.messages.find((m) => m.role === "user");
    $("#title").textContent = first ? first.text.split("\n")[0].slice(0, 80) : "새 대화";
    s.pending_approvals.forEach(approvalCard);
    subscribe(id);
  } catch (e) {
    clearLog();
    notice(`세션을 열 수 없습니다: ${e.message}`, "notice error");
  }
  if (!keepScroll) scrollDown(true);
  loadSessions();
}

async function newSession() {
  const { id } = await api("/api/sessions", { method: "POST" });
  location.hash = id; // hashchange 가 연다
  return id;
}

// ---- 입력 ----
async function send(text) {
  if (!state.id) {
    const id = await newSession();
    state.id = id;
    await subscribe(id);
    loadSessions();
  }
  await api(`/api/sessions/${state.id}/messages`, { method: "POST", body: JSON.stringify({ text }) });
}

function autosize() {
  const t = $("#input");
  t.style.height = "auto";
  t.style.height = Math.min(t.scrollHeight, 240) + "px";
}

function updateHints() {
  const v = $("#input").value;
  const box = $("#skill-hints");
  const m = v.match(/^\/([\w.-]*)$/);
  const matches = m ? state.skills.filter((s) => s.name.startsWith(m[1])) : [];
  if (!matches.length) {
    box.hidden = true;
    return;
  }
  state.hintIndex = Math.min(state.hintIndex, matches.length - 1);
  box.replaceChildren(
    ...matches.map((s, i) => {
      const d = el("div", i === state.hintIndex ? "sel" : "");
      d.append(el("b", null, `/${s.name}`), " ", el("span", "dim", s.description));
      d.onmousedown = (e) => {
        e.preventDefault();
        pickHint(s.name);
      };
      return d;
    }),
  );
  box.hidden = false;
  box.matches = matches;
}

function pickHint(name) {
  $("#input").value = `/${name} `;
  $("#skill-hints").hidden = true;
  $("#input").focus();
}

$("#composer").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("#input");
  const text = input.value.trim();
  if (!text || state.running) return;
  input.value = "";
  autosize();
  $("#skill-hints").hidden = true;
  try {
    await send(text);
  } catch (err) {
    notice(`보내지 못했습니다: ${err.message}`, "notice error");
    input.value = text;
  }
});

$("#input").addEventListener("keydown", (e) => {
  const box = $("#skill-hints");
  if (!box.hidden && box.matches) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const n = box.matches.length;
      state.hintIndex = (state.hintIndex + (e.key === "ArrowDown" ? 1 : n - 1)) % n;
      updateHints();
      return;
    }
    if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey && $("#input").value.match(/^\/[\w.-]*$/))) {
      e.preventDefault();
      pickHint(box.matches[state.hintIndex].name);
      return;
    }
    if (e.key === "Escape") {
      box.hidden = true;
      return;
    }
  }
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
    e.preventDefault();
    $("#composer").requestSubmit();
  }
});
$("#input").addEventListener("input", () => {
  autosize();
  state.hintIndex = 0;
  updateHints();
});

$("#stop").addEventListener("click", () => {
  if (state.id) api(`/api/sessions/${state.id}/cancel`, { method: "POST" }).catch(() => {});
});
$("#new-session").addEventListener("click", () => {
  state.es?.close();
  state.id = null;
  location.hash = "";
  clearLog();
  showEmpty();
  setRunning(false);
  $("#title").textContent = "새 대화";
  $("#usage").textContent = "";
  loadSessions();
  $("#input").focus();
});
$("#toggle-sidebar").addEventListener("click", () => document.body.classList.toggle("side-open"));

window.addEventListener("hashchange", () => {
  const id = location.hash.slice(1);
  if (id && id !== state.id) openSession(id);
});

(async function init() {
  try {
    const info = await api("/api/info");
    $("#meta").textContent = `${info.provider}:${info.model} · ${info.cwd} · 승인 ${info.approval_mode} · v${info.version}`;
    state.skills = await api("/api/skills");
  } catch (e) {
    notice(`서버에 연결할 수 없습니다: ${e.message}`, "notice error");
  }
  const id = location.hash.slice(1);
  if (id) openSession(id);
  else loadSessions();
  $("#input").focus();
})();
