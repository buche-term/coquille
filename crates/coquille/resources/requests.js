// The requests view (`cq-requests`): the pending requests (`node.requests`: {id, title, details,
// approve, ignore}), one selected; the user approves or ignores each one. Those answered since it
// opened (`node.answered`: {id, title, details, outcome, kind: done | ignored | failed}) stay
// after them, done: what came of the answer, in place of the buttons. It says
// `{request, answer: "approve" | "ignore"}`, or `{dismiss: true}` (Escape). Keyboard: ↑/↓ (or
// k/j) select, Enter or a approves, i, Delete or Backspace ignores, Escape closes.
({
  render(node, ctx) {
    const { h } = ctx;
    const requests = Array.isArray(node.requests) ? node.requests : [];
    const answered = Array.isArray(node.answered) ? node.answered : [];
    // (The selection stays on the same request while it's there.)
    const st = ctx.state ?? { selected: 0, id: null };
    let selected = requests.findIndex((r) => r.id === st.id);
    if (selected < 0) selected = Math.min(st.selected ?? 0, Math.max(0, requests.length - 1));
    const select = (i) => ctx.setState({ selected: i, id: requests[i] ? requests[i].id : null });
    const answer = (i, what) => {
      if (requests[i]) ctx.send({ request: requests[i].id, answer: what });
    };
    const onKeyDown = ctx.on(
      (e) => {
        if (e.ctrlKey || e.altKey || e.metaKey) return;
        switch (e.key) {
          case "ArrowDown":
          case "j":
            return select(Math.min(selected + 1, requests.length - 1));
          case "ArrowUp":
          case "k":
            return select(Math.max(selected - 1, 0));
          case "Enter":
          case "a":
            return answer(selected, "approve");
          case "i":
          case "Delete":
          case "Backspace":
            return answer(selected, "ignore");
          case "Escape":
            return ctx.send({ dismiss: true });
        }
      },
      { prevent: ["ArrowDown", "ArrowUp", "j", "k", "Enter", "a", "i", "Delete", "Backspace", "Escape"] },
    );
    const onClick = (e) => {
      if (e.at !== undefined) select(Number(e.at));
    };
    const button = (i, label, what) =>
      h("button", { tabindex: "-1", onClick: ctx.on(() => answer(i, what), { stop: true }) }, label);
    return h(
      "div",
      { class: "cq-requests", tabindex: "0", focus: "requests", onKeyDown },
      h(
        "ul",
        { class: "cq-list", onClick },
        requests.map((r, i) =>
          h(
            "li",
            { key: r.id, "data-at": String(i), class: i === selected ? "cq-request cq-selected" : "cq-request", ...(i === selected ? { reveal: r.id } : {}) },
            h("div", { class: "cq-title" }, r.title),
            h("ul", { class: "cq-details" }, (r.details ?? []).map((line, j) => h("li", { key: j }, line))),
            button(i, r.approve, "approve"),
            button(i, r.ignore, "ignore"),
          ),
        ),
      ),
      answered.length
        ? h(
            "ul",
            { class: "cq-list cq-answered" },
            answered.map((r) =>
              h(
                "li",
                { key: "done:" + r.id, class: `cq-request cq-done cq-${r.kind}` },
                h("div", { class: "cq-title" }, r.title),
                h("ul", { class: "cq-details" }, (r.details ?? []).map((line, j) => h("li", { key: j }, line))),
                h("div", { class: "cq-outcome" }, h("span", { class: "cq-mark" }, r.kind === "done" ? "✓" : r.kind === "ignored" ? "–" : "✗"), r.outcome),
              ),
            ),
          )
        : null,
      requests.length || answered.length ? null : h("p", { class: "cq-empty" }, "No pending requests."),
      requests.length ? h("p", { class: "cq-help" }, "↑↓ select · Enter/a approve · i ignore · Esc close") : null,
    );
  },
  style: `
    .cq-requests { font-family: var(--bu-font-sans, sans-serif); padding: 0.4em 0.75em 0.5em; outline: none; }
    .cq-list { list-style: none; margin: 0; padding: 0; }
    .cq-request { padding: 0.35em 0.5em; border-left: 3px solid transparent; cursor: pointer; }
    .cq-request.cq-selected { border-left-color: orange; background: rgba(255, 165, 0, 0.08); }
    .cq-title { font-weight: bold; }
    .cq-details { margin: 0.2em 0 0.4em; padding-left: 1.2em; font-size: 0.9em; }
    .cq-details li { font-family: var(--bu-font-mono, monospace); }
    button { margin-right: 0.5em; padding: 0.15em 0.8em; cursor: pointer; font: inherit; }
    .cq-empty, .cq-help { opacity: 0.6; font-size: 0.85em; margin: 0.3em 0 0; }
    .cq-done { cursor: default; border-left-color: var(--cq-done); background: color-mix(in srgb, var(--cq-done) 8%, transparent); }
    .cq-done .cq-title, .cq-done .cq-details { opacity: 0.6; }
    .cq-done.cq-done { --cq-done: #4caf50; }
    .cq-done.cq-ignored { --cq-done: #888; }
    .cq-done.cq-failed { --cq-done: #e5a50a; }
    .cq-outcome { color: var(--cq-done); font-weight: bold; animation: cq-in 0.25s ease-out; }
    .cq-mark { display: inline-block; width: 1.2em; }
    @keyframes cq-in { from { opacity: 0; transform: translateY(-2px); } }
  `,
})
