// model-gateway's web panel: plain JavaScript, no build step. It talks to the panel's JSON API
// (GET to read, POST with the header x-panel-request to change) and never puts text from the
// server into the page as HTML: every value goes in as text.
"use strict";

(() => {
  const $ = (id) => document.getElementById(id);

  // An element: h("button", {class: "primary", onclick: f}, "text", child, ...).
  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    for (const [name, value] of Object.entries(attrs || {})) {
      if (value === null || value === undefined || value === false) continue;
      if (name.startsWith("on")) el.addEventListener(name.slice(2), value);
      else if (name === "class") el.className = value;
      else if (name === "text") el.textContent = value;
      else if (value === true) el.setAttribute(name, "");
      else el.setAttribute(name, String(value));
    }
    for (const kid of kids.flat()) {
      if (kid === null || kid === undefined || kid === false) continue;
      el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
    }
    return el;
  }

  function fill(el, ...kids) {
    el.replaceChildren();
    for (const kid of kids.flat()) {
      if (kid !== null && kid !== undefined && kid !== false) el.append(kid instanceof Node ? kid : String(kid));
    }
  }

  const number = (n) => (n === null || n === undefined ? "" : Number(n).toLocaleString());
  function duration(secs) {
    secs = Math.max(0, Math.floor(secs || 0));
    if (secs < 120) return secs + "s";
    if (secs < 7200) return Math.floor(secs / 60) + "m";
    if (secs < 172800) return Math.floor(secs / 3600) + "h" + String(Math.floor((secs % 3600) / 60)).padStart(2, "0") + "m";
    return Math.floor(secs / 86400) + "d" + String(Math.floor((secs % 86400) / 3600)).padStart(2, "0") + "h";
  }
  const date = (secs) => (secs ? new Date(secs * 1000).toISOString().slice(0, 10) : "");
  const chip = (text, level) => h("span", { class: "chip " + (level || "") }, text);

  function table(headers, rows, empty) {
    if (!rows.length) return h("div", { class: "table-wrap" }, h("p", { class: "empty" }, empty));
    const head = h("tr", {}, headers.map((c) => h("th", { scope: "col", class: c.num ? "num" : null }, c.label)));
    return h("div", { class: "table-wrap" }, h("table", {}, h("thead", {}, head), h("tbody", {}, rows)));
  }

  // ---- talking to the panel ----

  // `poll`: the page's own polling, which does not keep the session alive.
  async function api(method, path, body, poll) {
    const options = { method, credentials: "same-origin", headers: {} };
    if (poll) options.headers["x-panel-poll"] = "1";
    if (method === "POST") {
      options.headers["content-type"] = "application/json";
      options.headers["x-panel-request"] = "1";
      options.body = JSON.stringify(body || {});
    }
    let resp;
    try {
      resp = await fetch(path, options);
    } catch (e) {
      throw { kind: "network", message: "The panel does not answer. Is it still running?" };
    }
    let data = null;
    try {
      data = await resp.json();
    } catch (e) {
      data = null;
    }
    if (resp.status === 401 && data && data.error && data.error.kind === "login" && path !== "/api/login") {
      showLogin();
    }
    if (!resp.ok) throw (data && data.error) || { kind: "failed", message: "The panel answered " + resp.status + "." };
    return data;
  }

  // The question, in the panel's own words, with its warnings apart, in a dialog; resolves to
  // true for yes.
  function ask(question, options, warnings) {
    options = options || {};
    const dialog = $("confirm");
    $("confirm-title").textContent = options.title || "Are you sure?";
    fill($("confirm-text"), String(question));
    fill($("confirm-extra"), (Array.isArray(warnings) ? warnings : []).map((w) => h("p", { class: "warning" }, "Warning: " + w)));
    $("confirm-yes").textContent = options.yes || "Yes, do it";
    return new Promise((resolve) => {
      dialog.returnValue = "";
      dialog.addEventListener("close", () => resolve(dialog.returnValue === "yes"), { once: true });
      dialog.showModal();
      dialog.querySelector("button[value=no]").focus();
    });
  }

  // A change: sent once; when the panel answers with a question, it is asked, and on yes the
  // same change is sent again with the token of the plan that was asked about. If the plan has
  // changed meanwhile the panel asks again, with the new question.
  async function act(path, body, options) {
    let plan = null;
    for (let round = 0; round < 3; round++) {
      try {
        return await api("POST", path, plan ? Object.assign({}, body, { plan }) : body);
      } catch (e) {
        if (e.kind !== "confirm" || !e.plan) throw e;
        if (!(await ask(e.message, options, e.warnings))) return null;
        plan = e.plan;
      }
    }
    throw { kind: "failed", message: "It kept changing while you were asked; look again later." };
  }

  let noticeTimer = null;
  function notify(text, level) {
    const el = $("notice");
    el.className = "notice " + (level || "");
    el.textContent = text;
    el.hidden = false;
    clearTimeout(noticeTimer);
    if (level !== "bad") noticeTimer = setTimeout(() => (el.hidden = true), 8000);
  }

  // Runs a change from a button: the button waits, the outcome is said.
  async function doing(button, work) {
    if (button) button.disabled = true;
    try {
      const result = await work();
      return result;
    } catch (e) {
      notify(e.message || String(e), "bad");
      return null;
    } finally {
      if (button) button.disabled = false;
    }
  }

  function showSecret(made) {
    $("secret-title").textContent = "New key for " + made.label;
    $("secret-text").textContent =
      "Give this key to the client now. It is shown only this once and cannot be shown again.";
    $("secret-value").value = made.key;
    $("secret-copied").textContent = "";
    $("secret-note").textContent = made.note || "";
    const dialog = $("secret");
    dialog.addEventListener("close", () => ($("secret-value").value = ""), { once: true });
    dialog.showModal();
    $("secret-value").select();
  }

  $("secret-copy").addEventListener("click", async () => {
    const input = $("secret-value");
    let copied = false;
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(input.value);
        copied = true;
      }
    } catch (e) {
      copied = false;
    }
    if (!copied) {
      input.focus();
      input.select();
      try {
        copied = document.execCommand("copy");
      } catch (e) {
        copied = false;
      }
    }
    $("secret-copied").textContent = copied
      ? "Copied."
      : "This browser does not let the page copy here: the key is selected, copy it with the menu.";
  });

  // ---- state ----

  const state = {
    view: "overview",
    status: null,
    location: null,
    built: new Set(),
    logAfter: 0,
    logLines: [],
    recent: null,
    firewall: null,
    firewallError: null,
    firewallAt: 0,
    access: null,
    accessError: null,
    chosen: new Map(),
    keys: null,
  };

  const running = () => (state.status && state.status.gateway) || null;

  // ---- the top bar ----

  function renderTop() {
    const s = state.status;
    const g = running();
    const chips = [];
    if (!s) chips.push(chip("connecting", "warn"));
    else if (g) {
      chips.push(chip((g.draining ? "DRAINING" : "UP") + " " + duration(g.uptime_secs), g.draining ? "warn" : "good"));
      if (g.public.configured) chips.push(chip("public " + (g.public.on ? "ON" : "OFF"), g.public.on ? "good" : "warn"));
      chips.push(chip("runs " + g.slots.in_use + " of " + g.slots.max, g.slots.free === 0 ? "warn" : ""));
      if (g.waiting_for_tools) chips.push(chip(g.waiting_for_tools + " waiting for tools", ""));
      if (g.idle) chips.push(chip(g.idle + " idle", ""));
      if (g.locked_addresses) chips.push(chip(g.locked_addresses + " locked out", "bad"));
      if (g.version_note) chips.push(chip("another version", "warn"));
    } else {
      const words = { not_running: "NOT RUNNING", unreachable: "UNREACHABLE", refused: "REFUSED" };
      chips.push(chip(words[s.conn] || s.conn, "bad"));
    }
    if (state.location && state.location.remote) chips.push(chip("on " + state.location.remote, ""));
    fill($("top-status"), chips);
  }

  function problem() {
    const s = state.status;
    if (!s || running()) return null;
    return h("div", { class: "notice bad" }, s.problem || "The gateway does not answer.");
  }

  // ---- views ----

  const views = {};

  views.overview = {
    build(el) {
      this.box = h("div");
      el.append(h("h2", {}, "Overview"), this.box);
    },
    render() {
      const g = running();
      if (!g) return fill(this.box, problem() || h("p", { class: "muted" }, "Asking the gateway ..."));
      const stat = (label, value, sub) =>
        h("div", { class: "stat" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value), sub ? h("div", { class: "sub" }, sub) : null);
      const errors = Object.entries(g.errors);
      const drain = h("button", { type: "button", onclick: (e) => drainClick(e.currentTarget, !g.draining) }, g.draining ? "Stop draining" : "Drain (refuse new runs)");
      const endAll = h("button", { type: "button", disabled: !(g.waiting_for_tools || g.idle), onclick: (e) => endWaiting(e.currentTarget, null) }, "End all waiting and idle runs");
      fill(
        this.box,
        g.version_note ? h("div", { class: "notice warn" }, g.version_note) : null,
        h("div", { class: "grid" },
          stat("State", g.draining ? "Draining" : "Up", "for " + duration(g.uptime_secs) + ", version " + g.version),
          stat("Runs in use", g.slots.in_use + " of " + g.slots.max, g.slots.per_key_default + " at most per key without a limit"),
          stat("Waiting for tool results", number(g.waiting_for_tools)),
          stat("Idle", number(g.idle), "finished, kept for the next message"),
          stat("Requests", number(g.requests), number(g.runs_started) + " runs started, " + number(g.busy_429) + " busy (429)"),
          stat("Public access", g.public.configured ? (g.public.on ? "On" : "Off") : "Nothing public", g.public.configured ? g.public.runs + " public runs now" : "no trusted proxy"),
          stat("Locked-out addresses", number(g.locked_addresses)),
          stat("Keys", g.keys.required ? number(g.keys.named_live) + " named" : "none needed", g.keys.unnamed ? g.keys.unnamed + " unnamed" : null),
          stat("Address", g.listen)),
        h("div", { class: "toolbar" }, drain, endAll, h("button", { type: "button", onclick: () => show("runs") }, "Go to the runs")),
        h("h3", {}, "Runs in progress"),
        runsTable(g.runs, false),
        h("h3", {}, "Errors since the start"),
        errors.length ? h("p", {}, errors.map(([k, n]) => k + " " + n).join(", ")) : h("p", { class: "muted" }, "None."),
        h("h3", {}, "Models"),
        h("p", {}, g.models.join(", "))
      );
    },
  };

  function runsTable(runs, actions) {
    const rows = runs.map((r) =>
      h("tr", {},
        h("td", { class: "mono" }, r.id),
        h("td", {}, duration(r.age_secs)),
        h("td", {}, r.waiting_secs === null ? "working" : (r.idle ? "idle " : "waiting ") + duration(r.waiting_secs)),
        h("td", {}, r.public ? chip("tunnel", "warn") : "direct"),
        h("td", {}, r.key),
        h("td", {}, r.model),
        h("td", {}, r.route + " (" + r.protocol + ")"),
        h("td", { class: "muted" }, "tools " + r.tools + ", images " + r.images + ", messages " + r.msgs + (r.stream ? ", streamed" : "")),
        actions
          ? h("td", { class: "actions" },
              r.waiting_secs !== null ? h("button", { type: "button", class: "small", onclick: (e) => endWaiting(e.currentTarget, r.id) }, "End") : null,
              h("button", { type: "button", class: "small", onclick: (e) => cancelRun(e.currentTarget, r.id) }, "Cancel"))
          : null));
    const headers = [{ label: "Run" }, { label: "Age" }, { label: "Now" }, { label: "Came" }, { label: "Key" }, { label: "Model" }, { label: "Route" }, { label: "Request" }];
    if (actions) headers.push({ label: "Actions" });
    return table(headers, rows, "No run is in progress.");
  }

  async function cancelRun(button, id) {
    const done = await doing(button, () => act("/api/runs/cancel", { id }, { yes: "Cancel the run" }));
    if (done) notify("Run " + id + " was cancelled.", "good");
    refreshStatus();
  }

  async function endWaiting(button, id) {
    const body = id ? { id } : {};
    const done = await doing(button, () => act("/api/runs/end", body, { yes: "End" }));
    if (done) notify(done.ended ? done.ended + " waiting or idle runs were ended." : "No run was waiting or idle.", "good");
    refreshStatus();
  }

  async function drainClick(button, on) {
    const done = await doing(button, () => act("/api/drain", { on }, { yes: "Drain" }));
    if (done) notify(done.draining ? "Draining: new runs are refused." : "No longer draining: new runs are taken.", "good");
    refreshStatus();
  }

  views.runs = {
    build(el) {
      this.filter = h("input", { type: "text", id: "runs-filter", placeholder: "id, key, model, route, tunnel ..." });
      this.filter.addEventListener("input", () => this.render());
      this.box = h("div");
      el.append(
        h("h2", {}, "Runs"),
        h("div", { class: "toolbar" },
          h("label", { for: "runs-filter", class: "sr-only" }, "Filter the runs"),
          h("div", { class: "grow" }, this.filter),
          h("button", { type: "button", onclick: (e) => endWaiting(e.currentTarget, null) }, "End all waiting and idle runs"),
          h("button", { type: "button", onclick: () => refreshStatus() }, "Refresh")),
        this.box);
    },
    render() {
      const g = running();
      if (!g) return fill(this.box, problem());
      const words = this.filter.value.trim().toLowerCase();
      const runs = g.runs.filter((r) => !words || [r.id, r.key, r.model, r.route, r.protocol, r.public ? "tunnel" : "direct"].some((f) => f.toLowerCase().includes(words)));
      fill(this.box, runsTable(runs, true));
    },
  };

  views.keys = {
    build(el) {
      this.label = h("input", { type: "text", id: "key-label", required: true, maxlength: 64, placeholder: "phone" });
      this.expires = h("input", { type: "number", id: "key-expires", min: 1, max: 3650, placeholder: "never" });
      this.maxRuns = h("input", { type: "number", id: "key-runs", min: 1, max: 1024, placeholder: "the default" });
      this.models = h("input", { type: "text", id: "key-models", placeholder: "all, or e.g. haiku,sonnet" });
      this.mode = h("select", { id: "key-mode" }, h("option", { value: "inherit" }, "Gateway default"),
        h("option", { value: "cli" }, "Interactive CLI"), h("option", { value: "json" }, "Print JSON"));
      this.routes = ["chat", "responses", "completions", "messages"].map((r) => ({ name: r, box: h("input", { type: "checkbox", id: "route-" + r }) }));
      const form = h("form", { class: "card", onsubmit: (e) => { e.preventDefault(); this.create(e.submitter); } },
        h("h3", {}, "New key"),
        h("div", { class: "form-grid" },
          h("div", {}, h("label", { for: "key-label" }, "Label"), this.label),
          h("div", {}, h("label", { for: "key-expires" }, "Expires after (days)"), this.expires),
          h("div", {}, h("label", { for: "key-runs" }, "Runs at once"), this.maxRuns),
          h("div", {}, h("label", { for: "key-models" }, "Models"), this.models),
          h("div", {}, h("label", { for: "key-mode" }, "Claude mode"), this.mode)),
        h("fieldset", { class: "plain" }, h("legend", {}, "Routes (none ticked: all)"),
          this.routes.map((r) => h("label", { class: "check", for: "route-" + r.name }, r.box, r.name))),
        h("div", { class: "form-actions" }, h("button", { type: "submit", class: "primary" }, "Make the key")));
      this.rotateDays = h("input", { type: "number", id: "rotate-days", min: 1, max: 3650, placeholder: "keep" });
      this.box = h("div");
      el.append(
        h("h2", {}, "Keys"),
        form,
        h("div", { class: "toolbar" },
          h("label", { for: "rotate-days" }, "New expiry when rotating (days)"),
          h("div", {}, this.rotateDays),
          h("span", { class: "spacer" }),
          h("button", { type: "button", onclick: (e) => this.prune(e.currentTarget) }, "Remove the revoked keys"),
          h("button", { type: "button", onclick: () => this.load() }, "Refresh")),
        this.box);
    },
    async load() {
      try {
        state.keys = await api("GET", "/api/keys");
        this.render();
      } catch (e) {
        fill(this.box, h("div", { class: "notice bad" }, e.message));
      }
    },
    render() {
      const list = state.keys;
      if (!list) return;
      const rows = list.keys.map((k) =>
        h("tr", {},
          h("td", { class: "mono" }, k.id),
          h("td", {}, k.label),
          h("td", {}, chip(k.state, k.live ? (k.state.startsWith("expired") ? "bad" : "good") : "")),
          h("td", {}, date(k.created)),
          h("td", { class: "muted" }, k.limits || "none of its own"),
          h("td", { class: "actions" },
            k.live ? h("button", { type: "button", class: "small", onclick: () => this.edit(k) }, "Edit") : null,
            k.live ? h("button", { type: "button", class: "small", onclick: (e) => this.rotate(e.currentTarget, k) }, "Rotate") : null,
            k.live ? h("button", { type: "button", class: "small", onclick: (e) => this.revoke(e.currentTarget, k) }, "Revoke") : null)));
      fill(this.box,
        h("p", { class: "muted" }, list.from_gateway ? "Kept by the gateway on the other machine, in " + (list.file || "its keys file") + "." : "Kept in " + (list.file || "the keys file") + "."),
        table([{ label: "Id" }, { label: "Label" }, { label: "State" }, { label: "Made" }, { label: "Limits" }, { label: "Actions" }], rows, "No keys yet."));
    },
    async create(button) {
      const list = (text) => text.split(",").map((s) => s.trim()).filter(Boolean);
      const routes = this.routes.filter((r) => r.box.checked).map((r) => r.name);
      const body = { label: this.label.value.trim() };
      if (this.expires.value) body.expires_days = Number(this.expires.value);
      if (this.maxRuns.value) body.max_runs = Number(this.maxRuns.value);
      if (this.models.value.trim()) body.models = list(this.models.value);
      if (routes.length) body.routes = routes;
      body.claude_mode = this.mode.value;
      const made = await doing(button, () => api("POST", "/api/keys", body));
      if (!made) return;
      this.label.value = this.expires.value = this.maxRuns.value = this.models.value = "";
      this.mode.value = "inherit";
      this.routes.forEach((r) => (r.box.checked = false));
      showSecret(made);
      this.load();
    },
    async rotate(button, k) {
      const body = { name: k.id };
      if (this.rotateDays.value) body.expires_days = Number(this.rotateDays.value);
      const made = await doing(button, () => act("/api/keys/rotate", body, { yes: "Rotate the key" }));
      if (made) showSecret(made);
      this.load();
    },
    async revoke(button, k) {
      const done = await doing(button, () => act("/api/keys/revoke", { name: k.id }, { yes: "Revoke the key" }));
      if (done) notify(done.note, "good");
      this.load();
    },
    // The key's own limits in a dialog, filled with what it has now.
    edit(k) {
      const dialog = $("key-edit");
      $("key-edit-title").textContent = "Edit the key " + k.label;
      $("edit-runs").value = k.max_runs || "";
      $("edit-models").value = k.models ? k.models.join(",") : "";
      $("edit-mode").value = k.claude_mode || "inherit";
      $("edit-expiry").value = "keep";
      $("edit-days").value = "";
      $("edit-days").disabled = true;
      $("edit-error").textContent = "";
      const boxes = ["chat", "responses", "completions", "messages"].map((r) => ({ name: r, box: h("input", { type: "checkbox", id: "edit-route-" + r, checked: !!(k.routes && k.routes.includes(r)) }) }));
      fill($("edit-routes"), boxes.map((r) => h("label", { class: "check", for: "edit-route-" + r.name }, r.box, r.name)));
      $("edit-expiry").onchange = () => ($("edit-days").disabled = $("edit-expiry").value !== "days");
      $("edit-save").onclick = async (e) => {
        e.preventDefault();
        const list = (text) => text.split(",").map((s) => s.trim()).filter(Boolean);
        const routes = boxes.filter((r) => r.box.checked).map((r) => r.name);
        const body = { name: k.id, max_runs: $("edit-runs").value ? Number($("edit-runs").value) : null };
        body.models = $("edit-models").value.trim() ? list($("edit-models").value) : null;
        body.routes = routes.length ? routes : null;
        if ($("edit-mode").value !== (k.claude_mode || "inherit")) body.claude_mode = $("edit-mode").value;
        if ($("edit-expiry").value === "never") body.never_expires = true;
        if ($("edit-expiry").value === "days") body.expires_days = Number($("edit-days").value);
        try {
          const done = await act("/api/keys/update", body, { title: "Change the key?", yes: "Change it" });
          if (!done) return;
          dialog.close();
          notify(done.note, "good");
          this.load();
        } catch (err) {
          $("edit-error").textContent = err.message || String(err);
        }
      };
      dialog.showModal();
      $("edit-runs").focus();
    },
    async prune(button) {
      const done = await doing(button, () => act("/api/keys/prune", {}, { yes: "Remove them" }));
      if (done) notify(done.note, "good");
      this.load();
    },
  };

  views.usage = {
    build(el) {
      this.days = h("select", { id: "usage-days" }, [1, 7, 14, 30, 90, 400].map((d) => h("option", { value: d, selected: d === 14 }, d === 1 ? "today (UTC)" : "the last " + d + " days")));
      this.group = h("select", { id: "usage-group" }, [["by_key", "by key"], ["by_model", "by model"], ["by_route", "by route"], ["by_day", "by day"], ["by_hour", "by hour (last 24 hours)"]].map(([v, t]) => h("option", { value: v }, t)));
      this.days.addEventListener("change", () => this.load());
      this.group.addEventListener("change", () => this.render());
      this.box = h("div");
      el.append(h("h2", {}, "Usage"),
        h("div", { class: "toolbar" },
          h("label", { for: "usage-days" }, "Period"), h("div", {}, this.days),
          h("label", { for: "usage-group" }, "Rows"), h("div", {}, this.group),
          h("button", { type: "button", onclick: () => this.load() }, "Refresh")),
        this.box);
    },
    async load() {
      try {
        this.data = await api("GET", "/api/usage?days=" + this.days.value);
        this.render();
      } catch (e) {
        fill(this.box, h("div", { class: "notice bad" }, e.message));
      }
    },
    render() {
      const u = this.data;
      if (!u) return;
      const reuse = (c) => {
        const total = c.input + c.cache_read + c.cache_creation;
        return total ? (Math.round(1000 * c.cache_read / total) / 10).toFixed(1) + "%" : "—";
      };
      const row = (name, c, strong) =>
        h("tr", { class: strong ? "total" : null },
          h(strong ? "th" : "td", strong ? { scope: "row" } : {}, name),
          [c.requests, c.runs, c.errors, c.input, c.output, c.cache_read, c.cache_creation].map((n) => h("td", { class: "num" }, number(n))),
          h("td", { class: "num" }, reuse(c)),
          h("td", { class: "num" }, duration(c.millis / 1000)));
      const headers = [{ label: "" }, ...["Requests", "Runs", "Errors", "Input", "Output", "Cache read", "Cache made", "Reuse", "Time"].map((l) => ({ label: l, num: true }))];
      const rows = [row("total", u.total, true), ...u[this.group.value].map((r) => row(r.name, r))];
      fill(this.box,
        h("p", { class: "muted" }, u.live ? "From the running gateway." : "From the usage file: no gateway answers."),
        h("p", { class: "muted" }, "Reuse shows the share of input tokens read from cache. A dash means no input tokens were reported."),
        table(headers, rows, "Nothing counted."));
    },
  };

  // ---- Access: public switch, recent visitors, the two lists at Cloudflare, Cloudflare Access ----

  views.access = {
    build(el) {
      this.publicBox = h("div");
      this.cancelPublic = h("input", { type: "checkbox", id: "cancel-public" });
      this.recentBox = h("div");
      this.fwBox = h("div");
      this.accessBox = h("div");
      this.blockInput = h("input", { type: "text", id: "block-address", placeholder: "203.0.113.9 or 203.0.113.0/24" });
      this.allowInput = h("input", { type: "text", id: "allow-address", placeholder: "203.0.113.9 or 203.0.113.0/24" });
      el.append(
        h("h2", {}, "Access"),
        h("div", { class: "card" }, h("h3", {}, "Public access (the tunnel switch)"), this.publicBox,
          h("label", { class: "check", for: "cancel-public" }, this.cancelPublic, "When switching off, also cancel the runs that came in through the tunnel")),
        h("div", { class: "card" }, h("h3", {}, "Recent visitors through the tunnel"),
          h("p", { class: "muted" }, "The client addresses of the last public requests, kept in the gateway's memory only."), this.recentBox),
        h("div", { class: "card" }, h("h3", {}, "Addresses at Cloudflare"),
          h("p", { class: "muted" }, "Two rules of the gateway's own among the zone's custom rules: a block list, and an allow list that refuses every address not on it. No other rule is touched."),
          this.fwBox,
          (this.forms = h("div", {},
          h("form", { class: "toolbar", onsubmit: (e) => { e.preventDefault(); this.change(e.submitter, "block", this.blockInput.value.trim(), true); } },
            h("label", { for: "block-address" }, "Block an address"), h("div", {}, this.blockInput),
            h("button", { type: "submit", class: "primary" }, "Block")),
          h("form", { class: "toolbar", onsubmit: (e) => { e.preventDefault(); this.change(e.submitter, "allow", this.allowInput.value.trim(), true); } },
            h("label", { for: "allow-address" }, "Allow an address"), h("div", {}, this.allowInput),
            h("button", { type: "submit" }, "Allow")),
          h("div", { class: "toolbar" }, h("button", { type: "button", onclick: () => this.loadFirewall() }, "Read Cloudflare again"))))),
        h("div", { class: "card" }, h("h3", {}, "Cloudflare Access"), this.accessBox));
    },
    render() {
      const g = running();
      if (!g) {
        fill(this.publicBox, problem());
      } else if (!g.public.configured) {
        fill(this.publicBox, h("p", {}, "No trusted proxy is configured: nothing is public, so the switch has no effect."));
      } else {
        const p = g.public;
        const button = h("button", { type: "button", class: p.on ? "danger" : "primary", onclick: (e) => this.setPublic(e.currentTarget, !p.on) },
          p.on ? "Switch public access off" : "Switch public access on");
        fill(this.publicBox,
          h("p", {}, chip(p.on ? "ON" : "OFF", p.on ? "good" : "warn"), " ",
            p.on ? "Requests through " + p.trusted_proxies.join(", ") + " are let in; " + p.runs + " public runs now."
              : "Requests through " + p.trusted_proxies.join(", ") + " are refused: " + p.refused + " since the switch; " + p.runs + " public runs still going."),
          button);
      }
      this.renderRecent();
    },
    renderRecent() {
      const r = state.recent;
      if (!r) return fill(this.recentBox, h("p", { class: "muted" }, "Asking the gateway ..."));
      if (r.error) return fill(this.recentBox, h("div", { class: "notice bad" }, r.error));
      const canChange = !!(state.location && state.location.cloudflare);
      const rows = r.visitors.map((v) =>
        h("tr", {},
          h("td", { class: "mono" }, v.address),
          h("td", { class: "num" }, number(v.count)),
          h("td", { class: "num" }, number(v.denied)),
          h("td", {}, duration(r.now - v.last) + " ago"),
          h("td", {}, v.key),
          h("td", {},
            v.locked ? chip("locked out", "bad") : null,
            v.blocked_by ? chip("blocked by " + v.blocked_by, "bad") : null,
            v.allowed_by ? chip("allowed by " + v.allowed_by, "good") : null,
            v.outside_allow_list ? chip("not on the allow list", "warn") : null,
            v.proxy ? chip("the proxy itself", "") : null),
          h("td", { class: "actions" },
            !v.blocked_by ? h("button", { type: "button", class: "small", disabled: v.proxy || !canChange, onclick: (e) => this.change(e.currentTarget, "block", v.address, true) }, "Block") : null,
            !v.allowed_by ? h("button", { type: "button", class: "small", disabled: v.proxy || !canChange, onclick: (e) => this.change(e.currentTarget, "allow", v.address, true) }, "Allow") : null)));
      fill(this.recentBox,
        r.note ? h("p", { class: "muted" }, r.note) : null,
        r.visitors.length ? table([{ label: "Address" }, { label: "Requests", num: true }, { label: "Refused", num: true }, { label: "Last" }, { label: "Last key" }, { label: "State" }, { label: "Actions" }], rows, "") : null);
    },
    renderFirewall() {
      this.forms.hidden = !!(state.firewallError && state.firewallError.kind === "not_set_up");
      if (state.firewallError) return fill(this.fwBox, h("div", { class: "notice " + (state.firewallError.kind === "not_set_up" ? "warn" : "bad") }, state.firewallError.message));
      const f = state.firewall;
      if (!f) return fill(this.fwBox, h("p", { class: "muted" }, "Reading Cloudflare ..."));
      const list = (rule, kind) => {
        if (rule.state === "edited") {
          return h("div", { class: "notice warn" },
            "The gateway's " + kind + " rule was changed by hand and is not overwritten: " + rule.why + ". Its expression: ",
            h("code", {}, rule.expression),
            kind === "block" ? h("div", { class: "toolbar" }, h("button", { type: "button", onclick: (e) => this.replace(e.currentTarget) }, "Replace it with a block of the address typed below")) : null);
        }
        const rows = rule.addresses.map((a) =>
          h("tr", {}, h("td", { class: "mono" }, a),
            h("td", { class: "actions" }, h("button", { type: "button", class: "small", onclick: (e) => this.change(e.currentTarget, kind, a, false) }, kind === "block" ? "Unblock" : "Remove"))));
        return table([{ label: "Address" }, { label: "Actions" }], rows, kind === "block" ? "Nothing is blocked." : "No allow list: every address may come (as far as Access and the keys let it).");
      };
      fill(this.fwBox,
        h("p", { class: "muted" }, "Zone " + f.zone + ", host " + f.host + "; the zone's " + f.other_rules + " other custom rules are never touched."),
        h("h4", {}, "Blocked"), list(f.block, "block"),
        h("h4", {}, "Allowed (allow list)"), list(f.allow, "allow"));
      if (f.note) notify(f.note, "good");
    },
    renderAccess() {
      if (state.accessError) return fill(this.accessBox, h("div", { class: "notice " + (state.accessError.kind === "not_set_up" ? "warn" : "bad") }, state.accessError.message));
      const a = state.access;
      if (!a) return fill(this.accessBox, h("p", { class: "muted" }, "Reading Cloudflare Access ..."));
      const rules = (p) =>
        h("div", { class: "rules" },
          p.include.length ? "include: " + p.include.join(", ") : "include: nobody",
          p.exclude.length ? h("div", {}, "exclude: " + p.exclude.join(", ")) : null,
          p.require.length ? h("div", {}, "require: " + p.require.join(", ")) : null);
      const parts = [h("p", { class: "muted" }, "Who may come through the tunnel at all is decided by Cloudflare Access, before the gateway asks for a key. Only an application's list of policies is ever changed here; the application is saved to " + ((state.location && state.location.backup_dir) || "the operator's config folder") + " first.")];
      if (a.note) parts.push(h("div", { class: "notice warn" }, a.note));
      for (const app of a.apps) {
        if (!state.chosen.has(app.id)) state.chosen.set(app.id, app.policies.map((p) => p.id));
        const chosen = state.chosen.get(app.id);
        const byId = new Map(a.policies.map((p) => [p.id, p]));
        const order = chosen.filter((id) => byId.has(id)).concat(a.policies.map((p) => p.id).filter((id) => !chosen.includes(id)));
        const items = order.map((id) => {
          const p = byId.get(id);
          const on = chosen.includes(id);
          const box = h("input", { type: "checkbox", id: "policy-" + id, checked: on, onchange: (e) => this.pick(app, id, e.currentTarget.checked) });
          const at = chosen.indexOf(id);
          return h("li", {},
            box,
            h("div", { class: "grow" },
              h("label", { for: "policy-" + id, class: "check" }, p.name, " ", chip(p.decision, p.decision === "deny" ? "bad" : p.everyone ? "warn" : "good"), on ? chip("precedence " + (at + 1), "") : null),
              h("div", { class: "rules" }, p.summary + (p.app_count !== null && p.app_count !== undefined ? "; used by " + p.app_count + " applications" : "")),
              rules(p)),
            on ? h("div", { class: "order" },
              h("button", { type: "button", class: "small", disabled: at === 0, "aria-label": "Move " + p.name + " up", onclick: () => this.move(app, id, -1) }, "Up"),
              h("button", { type: "button", class: "small", disabled: at === chosen.length - 1, "aria-label": "Move " + p.name + " down", onclick: () => this.move(app, id, 1) }, "Down")) : null);
        });
        parts.push(h("div", { class: "card" },
          h("h4", {}, "Application \"" + app.name + "\""),
          h("p", { class: "muted" }, app.kind + ", " + app.id),
          h("p", {}, "Domains: ", app.domains.join(", ")),
          h("p", {}, "Policies now: ", app.policies.length ? app.policies.map((p) => p.name + " (" + p.decision + ")").join(", ") : "none"),
          app.policies.filter((p) => !p.reusable).length ? h("div", { class: "notice warn" }, "Some of its policies belong to this application alone; saving a choice here replaces them with reusable ones.") : null,
          h("h4", {}, "Reusable policies of the account"),
          h("ul", { class: "policy-list" }, items),
          h("div", { class: "form-actions" },
            h("button", { type: "button", class: "primary", onclick: (e) => this.save(e.currentTarget, app) }, "Save the policies of this application"),
            h("button", { type: "button", onclick: () => { state.chosen.delete(app.id); this.renderAccess(); } }, "Undo my changes"))));
      }
      fill(this.accessBox, parts);
    },
    pick(app, id, on) {
      const ids = state.chosen.get(app.id).filter((x) => x !== id);
      if (on) ids.push(id);
      state.chosen.set(app.id, ids);
      this.renderAccess();
    },
    move(app, id, by) {
      const ids = state.chosen.get(app.id).slice();
      const at = ids.indexOf(id);
      const to = at + by;
      if (at < 0 || to < 0 || to >= ids.length) return;
      [ids[at], ids[to]] = [ids[to], ids[at]];
      state.chosen.set(app.id, ids);
      this.renderAccess();
    },
    async save(button, app) {
      const ids = state.chosen.get(app.id) || [];
      if (!ids.length) return notify("Choose at least one policy: an application without one lets nobody in.", "bad");
      const done = await doing(button, () => act("/api/access", { app: app.id, policies: ids }, { title: "Change Cloudflare Access?", yes: "Save" }));
      if (done) {
        notify(done.note, "good");
        state.chosen.delete(app.id);
      }
      this.loadAccess();
    },
    async setPublic(button, on) {
      const done = await doing(button, () => act("/api/public", { on, cancel_public: !on && this.cancelPublic.checked }, { yes: on ? "Switch on" : "Switch off" }));
      if (done) notify(done.note, "good");
      refreshStatus();
    },
    async change(button, list, address, add) {
      if (!address) return notify("Type an address first.", "bad");
      const done = await doing(button, () => act("/api/firewall", { list, address, add }, { title: "Change Cloudflare?", yes: "Yes, change it" }));
      if (done) {
        state.firewall = done;
        state.firewallError = null;
        state.firewallAt = Date.now();
        if (add) (list === "block" ? this.blockInput : this.allowInput).value = "";
        this.renderFirewall();
        this.loadRecent();
      } else {
        this.loadFirewall();
      }
    },
    async replace(button) {
      const address = this.blockInput.value.trim();
      if (!address) return notify("Type the address to block below first.", "bad");
      const done = await doing(button, () => act("/api/firewall", { list: "block", address, add: true, overwrite: true }, { title: "Replace the rule?", yes: "Replace it" }));
      if (done) {
        state.firewall = done;
        this.renderFirewall();
      }
    },
    async loadRecent(poll) {
      try {
        state.recent = await api("GET", "/api/recent", null, poll);
      } catch (e) {
        state.recent = { error: e.message };
      }
      if (state.view === "access") this.renderRecent();
    },
    async loadFirewall(poll) {
      try {
        state.firewall = await api("GET", "/api/firewall", null, poll);
        state.firewallError = null;
      } catch (e) {
        state.firewall = null;
        state.firewallError = e;
      }
      state.firewallAt = Date.now();
      if (state.view === "access") this.renderFirewall();
      this.loadRecent(poll);
    },
    async loadAccess() {
      try {
        state.access = await api("GET", "/api/access");
        state.accessError = null;
      } catch (e) {
        state.access = null;
        state.accessError = e;
      }
      if (state.view === "access") this.renderAccess();
    },
    load() {
      this.loadFirewall();
      this.loadAccess();
    },
  };

  // ---- Limits: the gateway's own, changed while it runs, saved to its config file to last ----

  views.limits = {
    build(el) {
      this.save = h("input", { type: "checkbox", id: "limits-save", checked: true });
      this.box = h("div");
      this.head = h("div");
      el.append(
        h("h2", {}, "Limits"),
        h("p", { class: "muted" }, "The gateway's limits. A live one changes at once: runs in progress keep the limits they started with, new runs get the new one. The others change only when the gateway starts again."),
        this.head,
        this.box);
    },
    async load() {
      try {
        this.data = await api("GET", "/api/limits");
        this.render();
      } catch (e) {
        fill(this.box, h("div", { class: "notice bad" }, e.message));
      }
    },
    render() {
      const v = this.data;
      if (!v) return fill(this.box, h("p", { class: "muted" }, "Asking the gateway ..."));
      const file = v.config_file;
      this.save.disabled = !file;
      if (!file) this.save.checked = false;
      fill(this.head,
        h("div", { class: "card" },
          h("h3", {}, "Lasting after a restart"),
          file
            ? h("p", {}, "The gateway reads its options from ", h("code", {}, file), " when it starts. A change saved there lasts; one that is not lasts until the gateway stops.")
            : h("p", {}, "The gateway was started without --config, so there is no file to save a change in: a change lasts until it stops. README, \"Limits that outlast a restart\", says how to move the limits into a file."),
          v.note ? h("div", { class: "notice warn" }, v.note) : null,
          h("label", { class: "check", for: "limits-save" }, this.save, "Save each change to the config file too"),
          h("div", { class: "toolbar" },
            h("button", { type: "button", disabled: !file, onclick: (e) => this.saveAll(e.currentTarget) }, "Save all live limits to the file now"),
            h("button", { type: "button", onclick: () => this.load() }, "Refresh"))));
      const rows = v.limits.map((l) => {
        let input = null;
        if (l.live) {
          if (l.kind === "pattern") {
            input = h("input", { type: "text", maxlength: 32, placeholder: "cc-{model}", value: l.value, "aria-label": l.name });
          } else if (l.kind === "switch" || l.kind === "choice") {
            input = h("select", { "aria-label": l.name }, l.options.map((o) => h("option", { value: o, selected: o === l.value }, o)));
          } else {
            input = h("input", { type: "number", min: l.min, max: l.max, value: l.value, "aria-label": l.name, class: "narrow" });
          }
        }
        const unit = l.kind === "seconds" ? "seconds (" + duration(Number(l.value)) + ")" : l.unit;
        return h("tr", {},
          h("td", {}, h("div", { class: "mono" }, l.name), h("div", { class: "muted small-text" }, l.help)),
          h("td", { class: "num" }, l.value, unit ? h("span", { class: "muted" }, " " + unit) : null),
          h("td", {},
            l.live ? chip("live", "good") : chip("at restart", ""),
            l.on_command_line ? chip("on the command line", "warn") : null),
          h("td", { class: "actions" },
            l.live ? [input, h("button", { type: "button", class: "small", onclick: (e) => this.apply(e.currentTarget, l.name, input.value) }, "Apply")] : h("span", { class: "muted" }, "changes at restart")));
      });
      fill(this.box, table([{ label: "Limit" }, { label: "Now", num: true }, { label: "" }, { label: "New value" }], rows, "No limits reported."));
    },
    async apply(button, name, value) {
      const done = await doing(button, () => act("/api/limits", { name, value: String(value).trim(), save: this.save.checked }, { title: name.startsWith("claude-names:") ? "Save Claude model names?" : "Change the limit?", yes: "Change it" }));
      if (done) notify(done.note, "good");
      this.load();
      refreshStatus();
    },
    async saveAll(button) {
      const done = await doing(button, () => act("/api/limits/save", {}, { title: "Save the limits?", yes: "Save" }));
      if (done) notify(done.note, "good");
      this.load();
    },
  };

  views.log = {
    build(el) {
      this.filter = h("input", { type: "text", id: "log-filter", placeholder: "show only lines with ..." });
      this.follow = h("input", { type: "checkbox", id: "log-follow", checked: true });
      this.filter.addEventListener("input", () => this.render());
      this.pre = h("pre", { class: "log", tabindex: 0, "aria-label": "The gateway's log" });
      el.append(h("h2", {}, "Log"),
        h("div", { class: "toolbar" },
          h("label", { for: "log-filter", class: "sr-only" }, "Filter the log"), h("div", { class: "grow" }, this.filter),
          h("label", { class: "check", for: "log-follow" }, this.follow, "Follow new lines")),
        this.pre);
    },
    async load(poll) {
      try {
        const got = await api("GET", "/api/log?after=" + state.logAfter, null, poll);
        if (got.lines.length && got.lines[0].n <= state.logAfter) state.logLines = [];
        for (const line of got.lines) {
          if (line.n > state.logAfter) {
            state.logLines.push(line.text);
            state.logAfter = line.n;
          }
        }
        if (state.logLines.length > 2000) state.logLines.splice(0, state.logLines.length - 2000);
        this.render();
      } catch (e) {
        this.pre.textContent = e.message;
      }
    },
    render() {
      const words = this.filter.value.trim().toLowerCase();
      const lines = words ? state.logLines.filter((l) => l.toLowerCase().includes(words)) : state.logLines;
      this.pre.textContent = lines.join("\n");
      if (this.follow.checked) this.pre.scrollTop = this.pre.scrollHeight;
    },
  };

  views.settings = {
    build(el) {
      this.box = h("div");
      this.current = h("input", { type: "password", id: "pw-current", autocomplete: "current-password", required: true });
      this.next = h("input", { type: "password", id: "pw-new", autocomplete: "new-password", required: true, minlength: 10 });
      this.again = h("input", { type: "password", id: "pw-again", autocomplete: "new-password", required: true, minlength: 10 });
      el.append(h("h2", {}, "Settings"), this.box,
        h("form", { class: "card", onsubmit: (e) => { e.preventDefault(); this.password(e.submitter); } },
          h("h3", {}, "Change the panel's password"),
          h("p", { class: "muted" }, "At least 10 characters. Every other session is logged out."),
          h("div", { class: "form-grid" },
            h("div", {}, h("label", { for: "pw-current" }, "Current password"), this.current),
            h("div", {}, h("label", { for: "pw-new" }, "New password"), this.next),
            h("div", {}, h("label", { for: "pw-again" }, "New password again"), this.again)),
          h("div", { class: "form-actions" }, h("button", { type: "submit", class: "primary" }, "Change the password"))));
    },
    render() {
      const l = state.location;
      const g = running();
      const kv = (pairs) => h("dl", { class: "kv" }, pairs.filter(([, v]) => v !== null && v !== undefined && v !== "").flatMap(([k, v]) => [h("dt", {}, k), h("dd", {}, String(v))]));
      const parts = [];
      if (l) {
        parts.push(h("div", { class: "card" }, h("h3", {}, "Where this panel points"),
          kv([
            ["Gateway", l.remote ? "on " + l.remote + ", through ssh" : "this machine's"],
            ["State directory", l.state_dir],
            ["Keys file", l.keys_file || "the one the running gateway uses"],
            ["Cloudflare zone", l.cloudflare ? l.cloudflare.zone : null],
            ["Public hostname", l.cloudflare ? l.cloudflare.host : null],
            ["Cloudflare account", l.cloudflare ? l.cloudflare.account || "not given (no Access view)" : null],
            ["Cloudflare", l.cloudflare_note],
            ["Access backups", l.backup_dir],
            ["Panel version", l.version],
          ])));
      }
      if (g) {
        const c = g.config;
        parts.push(h("div", { class: "card" }, h("h3", {}, "The gateway"),
          kv([
            ["Address", g.listen], ["Version", g.version], ["Process", g.pid], ["CLI", c.cli], ["Login", c.credential],
            ["Codex", c.codex ? c.codex + " for " + c.codex_models.join(", ") : "none"],
            ["Trusted proxies", c.trusted_proxies.join(", ") || "none"], ["CORS", c.cors_origins.join(", ") || "off"],
            ["State directory", c.state_dir],
          ])));
        const rows = Object.entries(g.limits).map(([k, v]) => h("tr", {}, h("td", { class: "mono" }, k), h("td", {}, String(v)), h("td", {}, g.live_limits.includes(k) ? "yes" : "")));
        parts.push(h("h3", {}, "Limits"), table([{ label: "Limit" }, { label: "Now" }, { label: "Changes while running" }], rows, ""));
      } else if (problem()) {
        parts.push(problem());
      }
      fill(this.box, parts);
    },
    async password(button) {
      if (this.next.value !== this.again.value) return notify("The two new passwords are not the same.", "bad");
      const done = await doing(button, () => api("POST", "/api/password", { current: this.current.value, new: this.next.value }));
      if (done) {
        this.current.value = this.next.value = this.again.value = "";
        notify(done.note, "good");
      }
    },
  };

  // ---- navigation and polling ----

  function show(name) {
    if (!Object.hasOwn(views, name)) name = "overview";
    state.view = name;
    for (const button of document.querySelectorAll("#nav button")) {
      if (button.dataset.view === name) button.setAttribute("aria-current", "page");
      else button.removeAttribute("aria-current");
    }
    for (const [key, view] of Object.entries(views)) {
      const el = $("view-" + key);
      el.hidden = key !== name;
      if (key === name && !state.built.has(key)) {
        view.build(el);
        state.built.add(key);
      }
    }
    document.title = $("view-" + name).dataset.title + " - model-gateway";
    $("nav").classList.remove("open");
    $("menu-button").setAttribute("aria-expanded", "false");
    if (location.hash !== "#" + name) history.replaceState(null, "", "#" + name);
    const view = views[name];
    if (view.render) view.render();
    if (name === "keys") view.load();
    if (name === "limits") view.load();
    if (name === "usage") view.load();
    if (name === "log") view.load();
    if (name === "access") view.load();
  }

  async function refreshStatus(poll) {
    try {
      state.status = await api("GET", "/api/status", null, poll);
    } catch (e) {
      if (e.kind === "login") return;
      state.status = { conn: "unreachable", problem: e.message, gateway: null };
    }
    renderTop();
    const view = views[state.view];
    if (["overview", "runs", "settings"].includes(state.view) || (state.view === "access" && view.render)) {
      if (state.built.has(state.view)) view.render();
    }
  }

  let timer = null;
  function poll() {
    clearInterval(timer);
    timer = setInterval(() => {
      if ($("app").hidden || document.hidden) return;
      refreshStatus(true);
      if (state.view === "log") views.log.load(true);
      if (state.view === "access") {
        views.access.loadRecent(true);
        if (Date.now() - state.firewallAt > 60000) views.access.loadFirewall(true);
      }
    }, 3000);
  }

  function showLogin() {
    clearInterval(timer);
    $("app").hidden = true;
    $("login").hidden = false;
    $("login-password").value = "";
    $("login-password").focus();
  }

  async function showApp() {
    $("login").hidden = true;
    $("app").hidden = false;
    try {
      state.location = await api("GET", "/api/location");
    } catch (e) {
      state.location = null;
    }
    await refreshStatus();
    show((location.hash || "#overview").slice(1));
    poll();
  }

  $("login-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const button = e.submitter;
    $("login-error").textContent = "";
    await doing(button, async () => {
      try {
        await api("POST", "/api/login", { password: $("login-password").value });
        $("login-password").value = "";
        await showApp();
      } catch (err) {
        $("login-error").textContent = err.message;
      }
    });
  });

  $("logout").addEventListener("click", async () => {
    try {
      await api("POST", "/api/logout", {});
    } catch (e) {
      // Logged out on this side either way.
    }
    showLogin();
  });

  for (const button of document.querySelectorAll("#nav button")) {
    button.addEventListener("click", () => show(button.dataset.view));
  }

  $("menu-button").addEventListener("click", () => {
    const open = $("nav").classList.toggle("open");
    $("menu-button").setAttribute("aria-expanded", String(open));
  });

  window.addEventListener("hashchange", () => {
    if (!$("app").hidden) show(location.hash.slice(1));
  });

  (async () => {
    try {
      const s = await api("GET", "/api/session");
      if (s.logged_in) await showApp();
      else showLogin();
    } catch (e) {
      showLogin();
      $("login-error").textContent = e.message;
    }
  })();
})();
