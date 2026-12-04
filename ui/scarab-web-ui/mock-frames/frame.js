// A mock plugin page for `just ui mock`. It speaks the scarab-frame/1
// bridge: says it is ready, takes the context (theme and data token), reads
// its own data route with the token, reports its height, asks the page to
// open a path under its bound `dashboard` link slot, and tells the page when
// its data route refused the token.
(function () {
  "use strict";
  var ctx = null;
  var data = null;
  var failed = false;
  var timer = null;
  var send = function (m) { m.v = 1; parent.postMessage(m, "*"); };
  var el = function (tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };

  function resize() {
    send({ type: "scarab:resize", height: Math.ceil(document.documentElement.getBoundingClientRect().height) });
  }

  function render() {
    var app = document.getElementById("app");
    app.replaceChildren();
    if (!ctx) { app.append(el("p", "muted", "Waiting for Scarab…")); resize(); return; }
    if (ctx.point === "run_panel") {
      var gates = ctx.gates || [];
      app.append(el("p", "row", gates.length + " gate" + (gates.length === 1 ? "" : "s") + " of argocd-prod in this Run: " +
        gates.map(function (g) { return g.id + " " + g.gate_state; }).join(", ")));
      resize();
      return;
    }
    var head = el("div", "row");
    head.append(el("b", "", "payments-api"), el("span", "mono", "gate " + (ctx.step ? ctx.step.gate_state : "?")));
    app.append(head);
    if (!data) { app.append(el("p", "muted", failed ? "Plugin unreachable: waiting for the next token." : "Reading Argo CD…")); resize(); return; }
    var steps = el("div", "steps");
    for (var i = 1; i <= data.steps; i++) steps.append(el("span", i < data.step ? "done" : i === data.step ? "now" : ""));
    app.append(steps);
    var line = el("div", "row");
    line.append(el("span", "", data.phase), el("span", "mono", "step " + data.step + "/" + data.steps + " · " + data.weight + "% · " + data.message));
    app.append(line);
    var bar = el("div", "bar");
    var fill = el("i");
    fill.style.width = data.weight + "%";
    bar.append(fill);
    app.append(bar);
    // The link slot an admin bound: the page opens it under its base URL.
    if (ctx.links && ctx.links.indexOf("dashboard") >= 0) {
      var open = el("button", "link", "Open in Argo CD");
      open.type = "button";
      open.addEventListener("click", function () {
        send({ type: "scarab:open-link", link: "dashboard", path: "/applications/argocd/" + encodeURIComponent(data.app) });
      });
      app.append(open);
    }
    resize();
  }

  function load() {
    if (!ctx || ctx.point !== "step_panel") return;
    fetch("api/data", { headers: { Authorization: "Bearer " + ctx.token } })
      .then(function (r) {
        // A refused token: ask the page for a new one, and wait for the
        // context that carries it.
        if (r.status === 401) send({ type: "scarab:token-refused" });
        if (!r.ok) throw new Error(String(r.status));
        return r.json();
      })
      .then(function (d) { data = d; failed = false; render(); })
      .catch(function () { failed = true; render(); });
  }

  window.addEventListener("message", function (ev) {
    if (ev.source !== parent) return;
    var m = ev.data;
    if (!m || m.v !== 1 || m.type !== "scarab:context") return;
    ctx = m.context;
    var root = document.documentElement.style;
    Object.keys(ctx.theme.tokens).forEach(function (k) { root.setProperty(k, ctx.theme.tokens[k]); });
    document.documentElement.style.colorScheme = ctx.theme.mode;
    render();
    load();
    // Poll while the gate is open; stop once it is decided.
    clearInterval(timer);
    if (ctx.step && ctx.step.gate_state === "open") timer = setInterval(load, 5000);
  });
  send({ type: "scarab:ready" });
})();
