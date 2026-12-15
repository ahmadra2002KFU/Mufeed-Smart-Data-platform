// Shared helpers for every page: API calls, header, formatting, labels.

const $ = (sel, el = document) => el.querySelector(sel);

function esc(v) {
  return String(v ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
}

function param(name) {
  return new URLSearchParams(location.search).get(name);
}

const onLoginPage = () => location.pathname.endsWith("/login.html");

// The session is an HttpOnly cookie the browser sends by itself; scripts never see it.
// 401 = not signed in (or the session ended): go to the sign-in page and come back after.
async function api(method, url, body) {
  const headers = {};
  let payload;
  if (body instanceof ArrayBuffer || body instanceof Blob) {
    payload = body;
    headers["Content-Type"] = "application/octet-stream";
  } else if (body !== undefined) {
    payload = JSON.stringify(body);
    headers["Content-Type"] = "application/json";
  }
  const res = await fetch(url, { method, headers, body: payload });
  const data = await res.json().catch(() => ({}));
  if (res.status === 401 && !onLoginPage()) {
    location.href = `login.html?next=${encodeURIComponent(location.pathname + location.search)}`;
  }
  if (!res.ok) throw new Error(data.error || `خطأ ${res.status}`);
  return data;
}

// The signed-in user: { id, name, role, must_change, perms: [...], managed_sectors: [...] }.
// Permissions only hide what the user cannot do; the server checks every call itself.
let ME = null;
function me() {
  me.promise ??= api("GET", "/api/me").then((m) => (ME = m));
  return me.promise;
}
const can = (perm) => !!ME?.perms.includes(perm);

// Shows a secret (a temporary password) once, with a copy button.
function showSecret(title, text, secret) {
  const d = document.createElement("dialog");
  d.className = "secret";
  d.innerHTML = `
    <h2>${esc(title)}</h2>
    <p>${esc(text)}</p>
    <div class="secret-value" dir="ltr">${esc(secret)}</div>
    <div class="toolbar"><button type="button" class="primary" data-copy>نسخ</button><button type="button" data-close>إغلاق</button></div>`;
  document.body.append(d);
  d.querySelector("[data-copy]").onclick = async () => {
    try { await navigator.clipboard.writeText(secret); toast("نُسخت"); } catch { toast("حدّدها وانسخها يدويًا", true); }
  };
  d.querySelector("[data-close]").onclick = () => d.close();
  d.addEventListener("close", () => d.remove());
  d.showModal();
}

function toast(msg, bad = false) {
  let t = $("#toast");
  if (!t) {
    t = document.createElement("div");
    t.id = "toast";
    document.body.appendChild(t);
  }
  t.textContent = msg;
  t.className = "show" + (bad ? " bad" : "");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (t.className = ""), bad ? 6000 : 3500);
}

// Dates from the server are UTC: "YYYY-MM-DD HH:MM:SS" or "YYYY-MM-DD".
// Shown as "YYYY-MM-DD HH:MM" in local time: the form Excel users know, and it sorts correctly.
function fmtDate(s) {
  if (!s) return "";
  if (s.length <= 10) return s;
  const d = new Date(s.replace(" ", "T") + "Z");
  const two = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${two(d.getHours())}:${two(d.getMinutes())}`;
}

// Stored mobiles are digits (Saudi: 9665XXXXXXXX). Shown in the local form people use.
function fmtMobile(v) {
  if (!v) return "";
  if (v.length === 12 && v.startsWith("966")) return "0" + v.slice(3);
  return "+" + v;
}

function personName(p) {
  return p.name_ar || p.name_en || "—";
}

const LABELS = {
  roles: { user: "مستخدم", account_manager: "مدير حساب", crm: "فريق CRM", executive: "الإدارة التنفيذية", admin: "مدير المنصة" },
  sources: {
    grid: "الجدول", excel: "ملف Excel", approval: "اعتماد إدخال", manual: "يدوي", admin: "لوحة الإدارة", transfer: "اعتماد نقل",
    consultants: "المستشارون", seed: "بيانات تجريبية", account: "حساب المستخدم", setup: "إعداد الخادم", external: "خارج النظام",
    whatsapp: "واتساب",
  },
  tables: {
    persons: "بيانات الشخص", positions: "المنصب", contacts: "وسيلة تواصل", memos: "مذكرة", transfer_requests: "طلب نقل",
    consultant_links: "ربط مستشار",
  },
  fields: {
    name_ar: "الاسم بالعربية", name_en: "الاسم بالإنجليزية", status: "الحالة", entity_id: "الجهة", job_title_id: "المسمى",
    title_other: "المسمى (أخرى)", department: "الإدارة", region_id: "المنطقة الإدارية", started_on: "من", ended_on: "إلى", kind: "النوع", value: "القيمة",
    valid_from: "ساري من", valid_to: "ساري إلى", body: "النص", to_entity_id: "الجهة الجديدة", to_job_title_id: "المسمى الجديد",
    to_title_other: "المسمى (أخرى)", to_department: "الإدارة الجديدة", to_region_id: "المنطقة الجديدة", note: "ملاحظة", decision_note: "ملاحظة القرار",
    decided_at: "تاريخ القرار", consultant_id: "المستشار", linked_at: "تاريخ الربط", unlinked_at: "انتهاء الربط",
  },
  status: {
    active: "نشط", archived: "مؤرشف", pending: "بانتظار الاعتماد", approved: "معتمد", rejected: "مرفوض",
    draft: "بانتظار تأكيد المُرسل", cancelled: "ملغى",
    inactive: "غير نشط (انتهى العقد)", disabled: "موقوف",
  },
  kinds: { mobile: "جوال", email: "بريد" },
};
// A consultant's state: label and badge kind. Inactive means the contract ended: the consultant
// stays listed and linked, is no longer counted, and cannot be linked to anyone new.
const CONSULTANT_STATUS = { active: ["نشط", "ok"], inactive: ["غير نشط (انتهى العقد)", ""] };

// [page, label, permission needed to see the link]
const NAV = [
  ["index.html", "الرئيسية والبحث", "browse"],
  ["grid.html", "الجدول والإدخال", "add_contact"],
  ["consultants.html", "المستشارون", "consultant_names"],
  ["admin.html", "لوحة الإدارة", "admin"],
];

let META = null;
async function loadMeta(force = false) {
  if (!META || force) META = await api("GET", "/api/meta");
  return META;
}

async function renderHeader(active) {
  const header = document.createElement("header");
  header.className = "top";
  // Same title block as the project documents: name on the right, Mufeed logo on the left.
  header.innerHTML = `
    <a class="brand" href="index.html"><small>شركة مفيد · منصة داخلية</small><b>دليل العملاء الذكي</b></a>
    <nav></nav>
    <div class="who"></div>
    <a class="logo" href="index.html" title="مفيد"><img src="logo.png" alt="مفيد MUFEED"></a>`;
  const note = document.createElement("div");
  note.className = "proto-note";
  note.textContent = "نموذج أولي: البيانات تجريبية.";
  document.body.prepend(header, note);
  const footer = document.createElement("footer");
  footer.className = "foot";
  footer.textContent = "شركة مفيد · دليل العملاء الذكي · نموذج أولي";
  document.body.append(footer);
  try {
    const m = await me();
    if (m.must_change) { location.href = "login.html?change=1"; return; }
    $("nav", header).innerHTML = NAV.filter(([, , perm]) => can(perm))
      .map(([href, label]) => `<a href="${href}" class="${href === active ? "active" : ""}">${label}</a>`).join("");
    const here = encodeURIComponent(location.pathname + location.search);
    $(".who", header).innerHTML = `
      <span class="who-name"><b>${esc(m.name)}</b><small>${esc(LABELS.roles[m.role] ?? m.role)}</small></span>
      <a href="login.html?change=1&next=${here}">تغيير كلمة المرور</a>
      <button type="button" class="sign-out">خروج</button>`;
    $(".sign-out", header).onclick = async () => {
      try { await api("POST", "/api/auth/logout"); } finally { location.href = "login.html"; }
    };
  } catch (e) {
    toast(e.message, true);
  }
}

// Turns a change_log row into readable parts: [{ label, from?, to }].
// changeText() gives plain text (cell value: copy, filter, download); changeHtml() shows the
// same text with each value isolated (<bdi>) so dates, numbers and emails keep their order.
function describeChange(entry, meta) {
  const before = entry.before ? JSON.parse(entry.before) : {};
  const after = JSON.parse(entry.after);
  const skip = new Set([
    "id", "person_id", "created_by", "created_at", "author_id", "requested_by", "requested_at", "decided_by", "from_position_id", "linked_by",
  ]);
  const show = (k, v) => {
    if (v === null || v === "" || v === undefined) return "—";
    if (k === "entity_id" || k === "to_entity_id") return meta?.entities.find((e) => e.id === v)?.name ?? String(v);
    if (k === "job_title_id" || k === "to_job_title_id") return meta?.titles.find((t) => t.id === v)?.name ?? String(v);
    if (k === "region_id" || k === "to_region_id") return meta?.regions?.find((r) => r.id === v)?.name ?? String(v);
    // Consultant names only reach the pages of the roles allowed to see them (meta.consultants).
    if (k === "consultant_id") return meta?.consultants?.find((c) => c.id === v)?.name ?? `رقم ${v}`;
    if (k === "value" && after.kind === "mobile") return fmtMobile(v);
    if (k === "kind") return LABELS.kinds[v] ?? v;
    if (k === "status") return LABELS.status[v] ?? v;
    if (k.endsWith("_at") || k.endsWith("_on") || k.startsWith("valid_")) return fmtDate(v);
    return String(v);
  };
  const parts = [];
  for (const k of Object.keys(after)) {
    if (skip.has(k)) continue;
    const label = LABELS.fields[k] ?? k;
    if (entry.action === "insert") {
      if (after[k] !== null && after[k] !== "") parts.push({ label, to: show(k, after[k]) });
    } else if (JSON.stringify(before[k]) !== JSON.stringify(after[k])) {
      parts.push({ label, from: show(k, before[k]), to: show(k, after[k]) });
    }
  }
  return parts;
}

const changeText = (parts) =>
  parts.map((p) => `${p.label}: ${p.from === undefined ? "" : `${p.from} ← `}${p.to}`).join(" · ");
const changeHtml = (parts) =>
  parts.map((p) => `${esc(p.label)}: ${p.from === undefined ? "" : `<bdi>${esc(p.from)}</bdi> ← `}<bdi>${esc(p.to)}</bdi>`).join(" · ");

// ---- Excel-like sheets -------------------------------------------------------------------
// Users work in Excel, so every list in the app is shown as a sheet (Tabulator):
// row numbers, sort by clicking a column title, a filter box under each title, select cells
// (drag, Shift+arrows) and copy them with Ctrl+C straight into Excel, and "تنزيل Excel" for
// exactly the rows and columns shown. Sheets with editors edit on double click or Enter.

// Same matching rules as the server search (normalize in src/text.rs): hamza forms, ى/ي,
// ة/ه, no diacritics or tatweel, Arabic-Indic digits, case, punctuation.
function normalizeAr(v) {
  return String(v ?? "")
    .replace(/[\u200B-\u200F\u202A-\u202E\u2066-\u2069\uFEFF\u064B-\u065F\u0670\u0640]/g, "")
    .replace(/[أإآٱ]/g, "ا").replace(/[ىئ]/g, "ي").replace(/ة/g, "ه").replace(/ؤ/g, "و")
    .replace(/[\u0660-\u0669]/g, (d) => String(d.charCodeAt(0) - 0x0660))
    .replace(/[\u06F0-\u06F9]/g, (d) => String(d.charCodeAt(0) - 0x06F0))
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, " ")
    .trim();
}

// Column filter: every word typed must appear in the cell.
function textFilter(typed, cellValue) {
  const hay = normalizeAr(cellValue);
  return normalizeAr(typed).split(" ").every((w) => hay.includes(w));
}

// Cell formatters. Cell values are plain text; these only add a link, a badge or LTR direction.
const linkCell = (url) => (cell) => {
  const v = cell.getValue();
  return v === "" || v == null ? "" : `<a href="${url(cell.getRow().getData())}">${esc(v)}</a>`;
};
const ltrCell = (cell) => `<span class="ltr">${esc(cell.getValue())}</span>`;
const badgeCell = (kind) => (cell) => {
  const v = cell.getValue();
  return v ? `<span class="badge ${kind(cell.getRow().getData()) ?? ""}">${esc(v)}</span>` : "";
};

function sheet(el, { title, columnDefaults, ...options }) {
  const node = typeof el === "string" ? $(el) : el;
  const editable = options.columns.some((c) => c.editor);
  const table = new Tabulator(node, {
    textDirection: "rtl",
    layout: "fitDataStretch",
    maxHeight: "70vh",
    placeholder: "لا توجد بيانات",
    rowHeader: {
      resizable: false, frozen: true, width: 46, hozAlign: "center", headerSort: false, headerFilter: false,
      formatter: "rownum", cssClass: "row-num", download: false, clipboard: false,
    },
    selectableRange: 1,
    selectableRangeRows: true,
    // Without this every sheet focuses its first cell on load and the page scrolls to the last one.
    selectableRangeAutoFocus: false,
    // Tabulator maps ← to "previous column", which is on the right in a right-to-left sheet.
    // Swap the arrows so they move the way they point on screen, as in Excel.
    keybindings: {
      navLeft: 39, navRight: 37,
      rangeJumpLeft: ["ctrl + 39", "meta + 39"], rangeJumpRight: ["ctrl + 37", "meta + 37"],
      rangeExpandLeft: "shift + 39", rangeExpandRight: "shift + 37",
      rangeExpandJumpLeft: ["ctrl + shift + 39", "meta + shift + 39"], rangeExpandJumpRight: ["ctrl + shift + 37", "meta + shift + 37"],
    },
    editTriggerEvent: "dblclick",
    clipboard: "copy",
    clipboardCopyRowRange: "range",
    clipboardCopyStyled: false,
    clipboardCopyConfig: { rowHeaders: false, columnHeaders: false },
    downloadConfig: { rowHeaders: false },
    columnDefaults: { headerFilter: "input", headerFilterPlaceholder: "تصفية…", headerFilterFunc: textFilter, ...columnDefaults },
    ...options,
  });
  const picks = options.columns.some((c) => c.cssClass === "pick-col");
  if (title) addSheetBar(table, node, title, editable, picks);
  return table;
}

// Bar above a sheet: rows shown, clear filters, hints, and download as Excel.
function addSheetBar(table, node, title, editable, picks) {
  const bar = document.createElement("div");
  bar.className = "sheet-bar";
  const hints = [
    editable ? "للتعديل: انقر مرتين على الخلية أو اضغط Enter" : "",
    picks ? "الخلية ذات ▾ تفتح قائمتها بنقرة" : "",
    "للنسخ: حدّد الخلايا ثم Ctrl+C",
  ].filter(Boolean);
  bar.innerHTML = `
    <span class="count"></span>
    <button type="button" class="clear-filters" hidden>إلغاء التصفية</button>
    <span class="grow"></span>
    <span class="hint">${hints.join(" · ")}</span>
    <button type="button" class="download" title="الصفوف والأعمدة المعروضة الآن">تنزيل Excel</button>`;
  node.before(bar);
  const update = () => {
    const shown = table.getDataCount("active");
    const total = table.getDataCount();
    bar.querySelector(".count").textContent = shown === total ? `${total} صف` : `${shown} من ${total} صف`;
    bar.querySelector(".clear-filters").hidden = table.getHeaderFilters().length === 0;
  };
  table.on("renderComplete", update);
  table.on("dataFiltered", () => setTimeout(update));
  bar.querySelector(".clear-filters").onclick = () => table.clearHeaderFilter();
  bar.querySelector(".download").onclick = () => downloadXlsx(table, title);
}

// Downloads the rows and columns the sheet shows now (after sorting and filtering) as .xlsx.
// Tabulator builds the list (it skips columns marked download:false); the server writes the file.
function downloadXlsx(table, title) {
  table.download((list, options, setFileContents) => {
    const header = list.find((r) => r.type === "header");
    const body = {
      title,
      columns: header ? header.columns.map((c) => c?.value ?? "") : [],
      rows: list.filter((r) => r.type === "row").map((r) => r.columns.map((c) => c?.value ?? "")),
    };
    fetch("/api/sheet.xlsx", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) })
      .then(async (res) => {
        if (!res.ok) throw new Error((await res.json().catch(() => ({}))).error || `خطأ ${res.status}`);
        return res.blob();
      })
      .then((blob) => setFileContents(blob, blob.type))
      .catch((e) => toast(e.message, true));
  }, `${title}.xlsx`);
}

// A column that stores a code (id, role, status) but shows a label. The label is also what the
// filter offers and what is copied or downloaded. Pass editable to pick the value from a list.
function lookupCol(map, editable = false) {
  const label = (v) => map[v] ?? v;
  return {
    formatter: "lookup", formatterParams: map,
    headerFilter: "list", headerFilterParams: { values: map, clearable: true }, headerFilterFunc: "=",
    accessorDownload: label, accessorClipboard: label,
    ...(editable ? { editor: "list", editorParams: { values: map } } : {}),
  };
}

// The check result of entry rows (why a row is not ready): a narrow one-line column, placed at the
// end of the sheet; the full text shows on hover. link(rowData) may put a link before the text.
// The status badge stays at the start, so rows with a problem are still seen at once.
function msgCol(title, field, link) {
  return {
    title, field, width: 220, headerSort: false, cssClass: "msg-col",
    tooltip: (e, cell) => cell.getValue() || "",
    formatter: (cell) => {
      const l = link ? link(cell.getRow().getData()) : "";
      return `${l ? `${l} · ` : ""}${esc(cell.getValue())}`;
    },
  };
}

// For msgCol: a duplicate row links to the record it repeats.
const openExisting = (d) => (d.duplicate_of ? `<a href="person.html?id=${d.duplicate_of}" target="_blank">فتح السجل الموجود</a>` : "");

// ---- picking sector, entity, department, region and title from lists (decisions #29, #30) --
// Entry sheets (the grid, WhatsApp drafts, the approval queue) offer these as dropdowns, like
// Excel's validation lists: ▾ marks the cell and one click opens its list (double click and
// Enter too). The sector and the administrative region (CR-01) are picked from their lists only. The entity list holds the row's sector
// only; a name that is not in it may be typed, and the server adds it as a new entity of the
// row's sector (typed rows at once, Excel and WhatsApp rows on approval). The department list
// holds the departments already used in the row's entity, and a new one may be typed. A title that
// is not in the list is saved under «أخرى» (the server's rule), so it may be typed too.
const splitAliases = (s) => String(s ?? "").split(/[,،;؛\n]/).map((a) => a.trim()).filter(Boolean);

function entryChoices(meta) {
  const sectors = meta.sectors;
  const entities = meta.entities.filter((e) => e.status === "active");
  const titles = meta.titles.filter((t) => t.active).map((t) => t.name);
  // The same matching as the server (src/rows.rs): a sector by name or number; an entity by its
  // name or another name, and only when exactly one entity has it.
  const sectorOf = (text) => {
    const k = normalizeAr(text);
    return k ? sectors.find((s) => normalizeAr(s.name) === k || String(s.sort_order) === k) : undefined;
  };
  const entityOf = (text) => {
    const k = normalizeAr(text);
    if (!k) return undefined;
    const found = entities.filter((e) => [e.name, ...splitAliases(e.aliases)].some((n) => normalizeAr(n) === k));
    return found.length === 1 ? found[0] : undefined;
  };
  return {
    sector: () => sectors.map((s) => s.name),
    entity: (row) => {
      const s = sectorOf(row.sector);
      return entities.filter((e) => !s || e.sector_id === s.id).map((e) => e.name);
    },
    department: (row) => {
      const e = entityOf(row.entity);
      return e ? meta.departments.filter((d) => d.entity_id === e.id).map((d) => d.name) : [];
    },
    region: () => meta.regions.map((r) => r.name),
    title: () => titles,
    // What else changes after a pick: the entity decides the sector, and a sector that is not the
    // entity's empties the entity. Returns { field: value } ({} when nothing changes).
    follow(row, field) {
      const e = entityOf(row.entity);
      if (field === "entity" && e) {
        const name = sectors.find((s) => s.id === e.sector_id)?.name;
        return name && name !== row.sector ? { sector: name } : {};
      }
      const s = sectorOf(row.sector);
      return field === "sector" && s && e && e.sector_id !== s.id ? { entity: "" } : {};
    },
  };
}

// One entry column picked from a page's entryChoices (getChoices() gives them once loaded). The
// rule lives here: the sector and the region from their lists only; entity, department and title
// may be typed.
const CLOSED_LISTS = ["sector", "region"];
const PICK_EMPTY = {
  entity: "لا جهة بهذا الاسم في القطاع؛ اكتب اسمها كاملًا لإضافتها جهةً جديدة (مع اختيار القطاع)",
  department: "لا إدارات مسجلة لهذه الجهة؛ اكتب اسم الإدارة",
};
const entryCol = (getChoices, field, opts = {}) =>
  pickCol((row) => getChoices()?.[field](row) ?? [], { freetext: !CLOSED_LISTS.includes(field), empty: PICK_EMPTY[field], ...opts });

// Saves one corrected cell of a waiting entry or a WhatsApp draft, then what follows from it
// (choices.follow: the entity's sector, or an emptied entity). Returns the server's last answer.
async function saveEntryCell(row, field, value, choices) {
  const url = `/api/entries/${row.getData().id}`;
  let out = await api("PATCH", url, { field, value: value ?? "" });
  for (const [f, v] of Object.entries(choices ? choices.follow(row.getData(), field) : {})) {
    out = await api("PATCH", url, { field: f, value: v });
    await row.update({ [f]: v });
  }
  return out;
}

// A column whose value is picked from a list. choices(rowData) gives the values; freetext lets a
// value that is not in the list be typed; empty is shown when the list has nothing; editable
// (optional) limits the rows that may change. The cell value stays plain text, so copy, filter
// and download are unchanged.
function pickCol(choices, { freetext = false, empty, editable } = {}) {
  const canEdit = (cell) => !editable || editable(cell);
  return {
    cssClass: "pick-col",
    editor: "list",
    editorParams: (cell) => ({
      values: choices(cell.getRow().getData()), autocomplete: true, freetext, allowEmpty: true, listOnEmpty: true,
      placeholderEmpty: empty ?? (freetext ? "لا خيارات بعد؛ اكتب القيمة" : "لا خيارات"),
    }),
    ...(editable ? { editable } : {}),
    formatter: (cell) => `${esc(cell.getValue())}${canEdit(cell) ? '<span class="pick" aria-hidden="true">▾</span>' : ""}`,
    cellClick: (e, cell) => {
      if (canEdit(cell) && !cell.getElement().classList.contains("tabulator-editing")) cell.edit();
    },
  };
}
