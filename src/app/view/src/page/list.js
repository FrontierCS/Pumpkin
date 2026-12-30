// The runs, newest first. A later read changes only the cells that differ, so that a selection of a
// row's text stays.

import { count, fill, follow, get, h, plural, POLL_MS, sentence, setKeys, setText, show, shown, tone, typing } from "./h.js";
import { returnedView } from "./returned.js";

/**
 * @typedef {{ runs: Array<ListedRun | Unlisted>, next: string | null }} Runs
 * @typedef {object} ListedRun a run as `ls --json` gives it
 * @property {string} id
 * @property {string | null} member the member whose job the run is, on a controller whose job names one
 * @property {string | null} task
 * @property {string} state "unread" for a run that another build made, whose page this build can't draw, and "building" or "unstarted" for a job whose run has no record
 * @property {Step | null} phase what a live run, or a job yet to start one, is doing
 * @property {number | null} ran_seconds
 * @property {{ usd: number | null, partial: boolean } | null} spent
 * @property {{ name: string, value: unknown }[] | null} result
 * @property {string | null} note
 * @property {number | null} requests
 * @property {Tokens | null} tokens
 * @property {string} [started_over] what the view found of the run's log when it last read it again from its start
 * @property {undefined} [error]
 * @typedef {{ name: string, seconds: number | null, bound_seconds: number | null, doing: string }} Step
 * @typedef {{ id: string, error: string }} Unlisted a run whose record can't be read
 * @typedef {{ input: number | null, output: number | null, cached: number | null }} Tokens
 */

const COLUMNS = [
  ["State", ""],
  ["Task", ""],
  ["Run", ""],
  ["Time", "num"],
  ["Bound", ""],
  ["Cost", "num"],
  ["Requests", "num"],
  ["Tokens in", "num"],
  ["Tokens out", "num"],
  ["", "rest"],
];

// After the run's id, when some run names its member.
const MEMBER = ["Member", ""];

// The states of a run that is live, or of a job yet to start one.
const LIVE = new Set(["building", "running"]);

// A span as `ls` shows it in its time column: `42s`, `3m07s` or `2h05m`; `-` for one the record
// doesn't give.
/** @param {number | null} seconds */
function columnSpan(seconds) {
  if (seconds === null) return "-";
  const [hours, minutes, secs] = [Math.floor(seconds / 3600), Math.floor((seconds % 3600) / 60), seconds % 60];
  /** @param {number} n */
  const pad = (n) => String(n).padStart(2, "0");
  if (hours) return hours + "h" + pad(minutes) + "m";
  return minutes ? minutes + "m" + pad(secs) + "s" : secs + "s";
}

// A bound as `ls` shows it: `of ` and its span without a trailing `00s` or `00m`, as `of 30m`.
/** @param {number | null} seconds */
function bound(seconds) {
  if (seconds === null) return "";
  const span = columnSpan(seconds);
  return "of " + (span.endsWith("00s") || span.endsWith("00m") ? span.slice(0, -3) : span);
}

// A cost as `ls` shows it: in dollars to the cent, with a `+` where a part of it has no price.
/** @param {ListedRun["spent"]} spent */
const spentShown = (spent) => (spent === null || spent.usd === null ? "-" : "$" + spent.usd.toFixed(2) + (spent.partial ? "+" : ""));

// A cell's class: `none` added for a count of nothing or one unknown, which the style fades.
/** @param {string} cls @param {string} text */
const faded = (cls, text) => (text === "-" || text === "0" || text === "" ? cls + " none" : cls);

export async function runsView() {
  const body = h("tbody");
  const summary = h("span", { class: "empty" });
  const button = h("button", { title: "Read the next page of runs, those older than the last one shown", onclick: () => older() }, "Older runs");
  const head = h("tr", {});
  const table = h("table", { class: "runs" }, h("thead", {}, head), body);
  // Whether the columns hold the member's, as `ls` shows it only when some run names one.
  /** @type {boolean | null} */
  let membered = null;
  const columns = () => (membered ? [...COLUMNS.slice(0, 3), MEMBER, ...COLUMNS.slice(3)] : COLUMNS);
  /** @type {Runs & { pages: number, marked: string | null }} */
  const state = { runs: [], next: null, pages: 1, marked: null };
  // Each run's row, by its id, made once and changed after.
  /** @type {Map<string, HTMLTableRowElement>} */
  const rows = new Map();
  const open = (/** @type {string} */ id) => (location.hash = "#/run/" + encodeURIComponent(id));
  // The runs whose result is open under their row, each with that row, which is made once and
  // filled when the run's page has been read.
  /** @type {Map<string, HTMLTableRowElement>} */
  const opened = new Map();
  // The row under each live run whose log started over, which says what the view found of it,
  // made once and changed after.
  /** @type {Map<string, HTMLTableRowElement>} */
  const notes = new Map();
  const note = (/** @type {ListedRun | Unlisted} */ run) => {
    const said = run.error === undefined ? run.started_over : undefined;
    if (said === undefined) {
      notes.delete(run.id);
      return [];
    }
    let tr = notes.get(run.id);
    if (!tr) {
      tr = /** @type {HTMLTableRowElement} */ (h("tr", { class: "detail" }, h("td", { class: "warn" }, said)));
      notes.set(run.id, tr);
    }
    const td = /** @type {HTMLTableCellElement} */ (tr.firstElementChild);
    td.colSpan = columns().length;
    setText(td, said);
    return [tr];
  };
  const toggle = (/** @type {string} */ id) => {
    if (!opened.delete(id)) {
      const cell = h("td", { class: "detail" }, h("span", { class: "empty" }, "Reading the result…"));
      opened.set(id, /** @type {HTMLTableRowElement} */ (h("tr", { class: "detail" }, cell)));
      get("/api/runs/" + encodeURIComponent(id)).then(
        (run) => fill(cell, run.result ? returnedView(run.result) : h("span", { class: "empty" }, "The run returned nothing.")),
        (error) => fill(cell, h("span", { class: "error" }, "Reading it failed: " + (error instanceof Error ? error.message : String(error)))),
      );
    }
    draw();
  };
  const opens = (/** @type {ListedRun | Unlisted} */ run) => run.error === undefined && run.state !== "unread";

  // A row's cells: each its class, title and text, and the state's its mark.
  /** @typedef {{ cls: string, title: string | null, text: string, mark?: string, span?: number }} Cell */
  const cells = (/** @type {ListedRun | Unlisted} */ run) => {
    if (run.error !== undefined) {
      return /** @type {Cell[]} */ ([
        { cls: "", title: null, text: "" },
        { cls: "task", title: null, text: "" },
        { cls: "id", title: null, text: run.id },
        { cls: "error", title: null, text: run.error, span: columns().length - 3 },
      ]);
    }
    const listed = /** @type {ListedRun} */ (run);
    const tokens = listed.tokens;
    const noLog = "Unknown: the run's log says nothing of its model requests yet";
    const noTokens = "Unknown: no response reported its tokens";
    const counted = (/** @type {number | null | undefined} */ n) => (n === null || n === undefined ? (tokens === null ? noLog : noTokens) : null);
    const task = listed.task ?? "";
    const phase = listed.phase;
    const said = phase ? phase.doing : (listed.note ?? "");
    const time = columnSpan(phase ? phase.seconds : listed.ran_seconds);
    const bounded = phase ? bound(phase.bound_seconds) : "-";
    const usd = spentShown(listed.spent);
    const toned = { live: LIVE.has(listed.state), state: listed.state, has_result: listed.result !== null };
    // A count alone: its unit is its column's head.
    const number = (/** @type {number | null | undefined} */ n) => count(n, "").trimEnd();
    return /** @type {Cell[]} */ ([
      { cls: "state", title: null, text: sentence(phase ? phase.name : listed.state), mark: "mark " + tone(toned) },
      { cls: "task", title: task || null, text: task },
      { cls: "id", title: null, text: listed.id },
      ...(membered ? [{ cls: "", title: null, text: listed.member ?? "-" }] : []),
      { cls: "num", title: null, text: time },
      { cls: faded("mono", bounded), title: null, text: bounded },
      { cls: faded("num", usd), title: null, text: usd },
      { cls: faded("num", number(listed.requests)), title: listed.requests === null ? noLog : null, text: number(listed.requests) },
      { cls: faded("num", number(tokens && tokens.input)), title: counted(tokens && tokens.input), text: number(tokens && tokens.input) },
      { cls: faded("num", number(tokens && tokens.output)), title: counted(tokens && tokens.output), text: number(tokens && tokens.output) },
      // A run with a result says so, in a word that opens the result under its row; any other run
      // says what it is doing, or how it ended.
      listed.result !== null ? { cls: "rest toggle", title: "Show or hide what the run returned", text: (opened.has(listed.id) ? "▾" : "▸") + " Result" } : { cls: "rest", title: said || null, text: said },
    ]);
  };
  // Sets `value` as `node`'s attribute `name`, null removing it, only where it differs.
  const attr = (/** @type {Element} */ node, /** @type {string} */ name, /** @type {string | null} */ value) => {
    if (value === null) node.removeAttribute(name);
    else if (node.getAttribute(name) !== value) node.setAttribute(name, value);
  };
  const row = (/** @type {ListedRun | Unlisted} */ run) => {
    const want = cells(run);
    let tr = rows.get(run.id);
    if (!tr || tr.children.length !== want.length) {
      tr = /** @type {HTMLTableRowElement} */ (h("tr", {}));
      for (const cell of want) tr.append(h("td", {}, cell.mark !== undefined ? h("span") : null, ""));
      rows.set(run.id, tr);
    }
    // Set at each draw, as a job's row turns into its run's once the run's record is begun.
    tr.onclick = (event) => (event.target instanceof Element && event.target.closest("td.toggle") ? toggle(run.id) : opens(run) && open(run.id));
    const listed = opens(run) ? /** @type {ListedRun} */ (run) : null;
    attr(tr, "class", (listed ? "link" : "unread") + (run.id === state.marked ? " on" : ""));
    attr(tr, "title", listed ? (LIVE.has(listed.state) ? "Live: open it to follow it" : "Open this run") : null);
    want.forEach((cell, at) => {
      const td = /** @type {HTMLElement} */ (tr.children[at]);
      attr(td, "class", cell.cls || null);
      attr(td, "title", cell.title === null ? null : shown(cell.title));
      attr(td, "colspan", cell.span === undefined ? null : String(cell.span));
      if (cell.mark !== undefined) attr(/** @type {Element} */ (td.firstElementChild), "class", cell.mark);
      const text = /** @type {Text} */ (td.lastChild);
      setText(text, cell.text);
    });
    return tr;
  };
  const draw = () => {
    const { runs } = state;
    if (!runs.length) return show(h("p", { class: "empty" }, "No runs here yet."));
    const members = runs.some((run) => run.error === undefined && run.member !== null);
    if (members !== membered) {
      membered = members;
      head.replaceChildren(...columns().map(([name, cls]) => h("th", { class: cls }, name)));
    }
    // Each run's row, under it the row that says its log started over, if it did, and the row of
    // its result, if that is open.
    const shown = runs.flatMap((run) => {
      const detail = opened.get(run.id);
      if (detail) /** @type {HTMLTableCellElement} */ (detail.firstElementChild).colSpan = columns().length;
      return [row(run), ...note(run), ...(detail ? [detail] : [])];
    });
    // Rows are moved only where the order changed, and the rows of unlisted runs removed.
    shown.forEach((tr, index) => {
      if (body.children[index] !== tr) body.insertBefore(tr, body.children[index] || null);
    });
    while (body.children.length > shown.length) /** @type {Element} */ (body.lastElementChild).remove();
    const ids = new Set(runs.map((run) => run.id));
    for (const id of rows.keys()) if (!ids.has(id)) rows.delete(id);
    for (const id of opened.keys()) if (!ids.has(id)) opened.delete(id);
    for (const id of notes.keys()) if (!ids.has(id)) notes.delete(id);
    setText(summary, plural(runs.length, "run") + (state.next ? " shown, the newest; older ones left out" : ""));
    button.hidden = !state.next;
    if (!table.isConnected) show(table, h("div", { class: "more" }, summary, button));
  };
  const read = async (/** @type {() => boolean} */ current) => {
    /** @type {Runs} */
    const list = await get("/api/runs");
    try {
      // The older pages too, as their runs may have ended or been deleted since.
      for (let page = 1; page < state.pages && list.next && current(); page++) {
        /** @type {Runs} */
        const { runs, next } = await get("/api/runs?before=" + encodeURIComponent(list.next));
        list.runs.push(...runs);
        list.next = next;
      }
    } catch (error) {
      if (current()) fill(summary, h("span", { class: "error" }, "Reading older runs failed: " + (error instanceof Error ? error.message : String(error))));
      return POLL_MS;
    }
    if (!current()) return null;
    Object.assign(state, list);
    draw();
    return list.runs.some((run) => run.error === undefined && LIVE.has(run.state)) ? POLL_MS : 10 * POLL_MS;
  };
  const older = () => {
    state.pages += 1;
    follow(read);
  };
  setKeys((event) => {
    if (typing()) return;
    const { runs } = state;
    const at = runs.findIndex((run) => run.id === state.marked);
    const step = { j: 1, ArrowDown: 1, k: -1, ArrowUp: -1 }[event.key];
    if (step && runs.length) {
      event.preventDefault();
      state.marked = runs[Math.max(0, Math.min(runs.length - 1, at + step))].id;
      draw();
      rows.get(state.marked)?.scrollIntoView({ block: "nearest" });
    } else if (event.key === "Enter" && runs[at] && opens(runs[at])) {
      open(runs[at].id);
    } else if (event.key === "Escape") {
      state.marked = null;
      draw();
    }
  });
  follow(read);
}
