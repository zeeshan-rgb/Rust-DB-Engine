"use strict";
// RustDB Studio. Everything shown comes from the REST API of the same server
// (docs/phase12/WEB_GUIDE.md). Texts from the database go into the page as text only,
// never as HTML.

const $ = (id) => document.getElementById(id);
const MAX_ROWS = 1000;

let token = sessionStorage.getItem("token");
let running = false;

function element(tag, className, ...children) {
  const e = document.createElement(tag);
  if (className) e.className = className;
  e.append(...children);
  return e;
}

function button(text, action) {
  const b = element("button", "", text);
  b.type = "button";
  b.addEventListener("click", action);
  return b;
}

/** Calls the API. Returns its status and its answer; a lost server is an answer too. */
async function call(method, path, body) {
  const headers = {};
  if (token) headers.Authorization = "Bearer " + token;
  if (body !== undefined) headers["Content-Type"] = "application/json";
  try {
    const response = await fetch("/api/v1/" + path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    return { status: response.status, ...(text ? JSON.parse(text) : {}) };
  } catch (e) {
    return { status: 0, error: { kind: "network", message: "The server does not answer. Is it still running?" } };
  }
}

const query = (sql, values) =>
  call("POST", "query", { sql, values, max_rows: MAX_ROWS, big_integers_as_text: true });

/** Whether the session is over; if so, starts again. */
async function ended(answer) {
  if (answer.status !== 401 && answer.status !== 410) return false;
  forget();
  await begin(answer.error ? answer.error.message : "");
  return true;
}

/** What to tell somebody whose SQL found the session over. Studio does not run it again by
 *  itself: what belonged to a lost transaction would then be saved at once. */
function lost(answer) {
  const undone = "If a transaction was open, it was rolled back.";
  // 401: the server did not know the session any more, so it ran nothing.
  const message = answer.status === 401
    ? "Not run: the session had ended, perhaps because the server was restarted. " + undone +
      " You can run it again now."
    : answer.error.message + ". " + undone + " Look at what was saved before you run anything again.";
  return { message };
}

/** Runs SQL that only reads. If the session is over, asks again in the new one. */
async function read(sql) {
  const answer = await query(sql);
  return (await ended(answer)) && token ? query(sql) : answer;
}

function forget() {
  token = null;
  sessionStorage.removeItem("token");
}

// ----- logging in

async function begin(message = "") {
  const status = await call("GET", "status");
  if (status.error) {
    $("login").hidden = false;
    $("app").hidden = true;
    $("login-error").textContent = status.error.message;
    return;
  }
  if (!status.login && !token) {
    const session = await call("POST", "sessions", {});
    if (session.error) message = session.error.message;
    else keep(session.token, "");
  }
  $("login").hidden = Boolean(token);
  $("app").hidden = !token;
  document.title = status.database + " - RustDB Studio";
  $("login-database").textContent = "Database " + status.database;
  $("database").textContent = status.database;
  $("login-error").textContent = message;
  if (!token) {
    $("user").focus();
    return;
  }
  const user = sessionStorage.getItem("user");
  $("who").textContent = user ? "Logged in as " + user : "";
  $("leave").hidden = !user;
  $("sql").focus();
  await loadTables();
}

function keep(newToken, user) {
  token = newToken;
  sessionStorage.setItem("token", token);
  sessionStorage.setItem("user", user);
}

$("login-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const user = $("user").value.trim().toLowerCase();
  const session = await call("POST", "sessions", { user, password: $("password").value });
  $("password").value = "";
  if (session.error) {
    $("login-error").textContent = session.error.message;
    $("password").focus();
    return;
  }
  keep(session.token, user);
  await begin();
});

$("leave").addEventListener("click", async () => {
  await call("DELETE", "sessions");
  forget();
  $("results").replaceChildren();
  $("sql").value = "";
  sessionStorage.removeItem("sql");
  await begin();
});

// ----- tables

async function loadTables() {
  const answer = await query("SHOW TABLES; SHOW VIEWS");
  if (await ended(answer)) return;
  showTransaction(answer);
  const list = $("tables");
  if (answer.error) {
    list.replaceChildren(element("li", "error", answer.error.message));
    return;
  }
  const [tables, views] = answer.results.map((result) => result.rows.map((row) => row[0]));
  if (tables.length + views.length === 0) {
    list.replaceChildren(element("li", "empty", "No tables yet. Make one with CREATE TABLE."));
    return;
  }
  list.replaceChildren(...tables.map((name) => tableItem(name)), ...views.map((name) => tableItem(name, true)));
}

function tableItem(name, isView) {
  const open = button("+", async () => {
    const shown = open.getAttribute("aria-expanded") === "true";
    if (shown) item.lastChild.remove();
    else {
      const answer = await query("SHOW COLUMNS FROM " + name);
      if (answer.error) return showError(answer.error);
      const columns = answer.results[0].rows.map(([column, type, notNull, primary]) => {
        const rules = primary ? " primary key" : notNull ? " not null" : "";
        return element("li", "", column + " ", element("span", "", type.toLowerCase() + rules));
      });
      item.append(element("ul", "columns", ...columns));
    }
    open.setAttribute("aria-expanded", String(!shown));
    open.textContent = shown ? "+" : "\u2212";
  });
  open.setAttribute("aria-expanded", "false");
  open.setAttribute("aria-label", "Columns of " + name);
  const show = button(name, () => {
    show_query(true);
    $("sql").value = "SELECT * FROM " + name + " LIMIT 100;";
    run();
  });
  show.className = "name";
  show.title = "Show the first rows";
  const item = element("li", "", element("div", "table", open, show));
  if (isView) item.firstChild.append(element("span", "kind", "view"));
  return item;
}

$("refresh").addEventListener("click", loadTables);

// ----- running SQL

function setRunning(on) {
  running = on;
  for (const id of ["run", "explain", "commit", "rollback", "refresh"]) $(id).disabled = on;
  $("cancel").hidden = !on;
  if (on) $("state").textContent = "Running";
}

async function run(sql) {
  if (running) return;
  if (sql === undefined) {
    const box = $("sql");
    const picked = box.value.slice(box.selectionStart, box.selectionEnd);
    sql = picked.trim() ? picked : box.value;
    sessionStorage.setItem("sql", box.value);
  }
  if (!sql.trim()) return;
  setRunning(true);
  const start = performance.now();
  const answer = await query(sql);
  setRunning(false);
  $("state").textContent = Math.round(performance.now() - start) + " ms";
  const over = await ended(answer);
  $("results").replaceChildren(...(answer.results || []).map(showResult));
  if (over) return showError(lost(answer));
  if (answer.error) showError(answer.error);
  showTransaction(answer);
  if (/\b(create|drop|rollback)\b/i.test(sql)) await loadTables();
}

function showTransaction(answer) {
  if ("in_transaction" in answer) $("transaction").hidden = !answer.in_transaction;
}

function showError(error) {
  const box = element("div", "result failed", error.message);
  $("results").append(box);
  box.scrollIntoView({ block: "nearest" });
}

function showResult(result) {
  const box = element("div", "result");
  if ("plan" in result) box.append(element("div", "grid", element("pre", "", result.plan)));
  else if ("affected" in result) {
    box.append(result.affected + (result.affected === 1 ? " row changed" : " rows changed"));
  } else if ("message" in result) box.append(result.message);
  else {
    const left = result.rows_left_out || 0;
    const count = result.rows.length + left;
    let text = count === 1 ? "1 row" : count + " rows";
    if (left) text += ", the first " + result.rows.length + " shown";
    const head = element("div", "result-head", text);
    if (result.rows.length) head.append(button("Save as CSV", () => saveCsv(result)));
    box.append(head, grid(result.columns, result.rows));
  }
  return box;
}

function grid(columns, rows, action) {
  const numeric = columns.map((_, i) => rows.some((r) => typeof r[i] === "number"));
  const cell = (value, i) => {
    if (value === null) return element("td", "null", "NULL");
    const text = typeof value === "object" ? JSON.stringify(value) : String(value);
    const td = element("td", numeric[i] ? "number" : "", text);
    if (text.length > 60) td.title = text;
    return td;
  };
  const head = element("tr", "", ...columns.map((c, i) => element("th", numeric[i] ? "number" : "", c)));
  const body = rows.map((row) => {
    const tr = element("tr", "", ...row.map(cell));
    if (action) tr.append(element("td", "", ...action(row)));
    return tr;
  });
  if (action) head.append(element("th"));
  return element("div", "grid", element("table", "", element("thead", "", head), element("tbody", "", ...body)));
}

function saveCsv({ columns, rows }) {
  const field = (v) => {
    if (v === null) return "";
    const text = typeof v === "object" ? JSON.stringify(v) : String(v);
    // An empty text is quoted, so that it differs from NULL.
    return text === "" || /[",\r\n]/.test(text) ? '"' + text.replaceAll('"', '""') + '"' : text;
  };
  const lines = [columns, ...rows].map((row) => row.map(field).join(",") + "\r\n");
  const link = element("a");
  link.href = URL.createObjectURL(new Blob(lines, { type: "text/csv" }));
  link.download = "result.csv";
  link.click();
  URL.revokeObjectURL(link.href);
}

$("run").addEventListener("click", () => run());
$("explain").addEventListener("click", () => {
  const box = $("sql");
  const picked = box.value.slice(box.selectionStart, box.selectionEnd).trim();
  run("EXPLAIN " + (picked || box.value));
});
$("commit").addEventListener("click", () => run("COMMIT"));
$("rollback").addEventListener("click", () => run("ROLLBACK"));
$("cancel").addEventListener("click", () => call("POST", "cancel", {}));
$("sql").addEventListener("keydown", (event) => {
  if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
    event.preventDefault();
    run();
  }
});

// ----- the server

function show_query(on) {
  $("query").hidden = !on;
  $("server").hidden = on;
  $("show-query").setAttribute("aria-pressed", String(on));
  $("show-server").setAttribute("aria-pressed", String(!on));
}

async function loadServer() {
  // One after the other: a session runs one request at a time.
  for (const [id, sql] of [["sessions", "SHOW SESSIONS"], ["status", "SHOW STATUS"]]) {
    const answer = await read(sql);
    if (!token) return;
    if (answer.error) $(id).replaceChildren(element("div", "failed", answer.error.message));
    else {
      const { columns, rows } = answer.results[0];
      const stop = (row) => [button("Stop", () => serverDo("STOP SESSION " + row[0]))];
      $(id).replaceChildren(grid(columns.map((c) => c.replaceAll("_", " ")), rows, id === "sessions" ? stop : null));
    }
  }
}

async function serverDo(sql) {
  $("server-state").textContent = "Running";
  const answer = await query(sql);
  const error = (await ended(answer)) ? lost(answer) : answer.error;
  $("server-state").textContent = error ? error.message : answer.results[0].message;
  if (token) await loadServer();
}

$("show-query").addEventListener("click", () => show_query(true));
$("show-server").addEventListener("click", () => {
  show_query(false);
  $("server-state").textContent = "";
  loadServer();
});
$("server-refresh").addEventListener("click", loadServer);
$("backup").addEventListener("click", () => serverDo("BACKUP"));

$("sql").value = sessionStorage.getItem("sql") || "";
begin();
