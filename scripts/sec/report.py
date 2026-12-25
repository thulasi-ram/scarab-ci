#!/usr/bin/env python3
"""Turn the scanners' SARIF files into one HTML report and a Markdown summary.

    report.py <sarif-dir> --root <repo> [--html out.html] [--summary out.md]
              [--blob-url https://github.com/<owner>/<repo>/blob/<sha>]
              [--fail-on <tool>]...

It first rewrites each SARIF file in place so GitHub code scanning accepts it
and shows something useful:
  * file URIs become relative to --root (cargo-deny writes absolute paths);
  * a cargo-deny finding's message gets its crate and advisory id in front,
    because cargo-deny puts those only in the fingerprints;
  * a finding with a suppression in force is taken out, because code scanning
    ignores SARIF suppressions and opens an alert. A `nosemgrep` comment in the
    code gives one. A suppression whose status is `rejected` or `underReview`
    is not in force, so its finding stays. The number taken out is printed for
    each tool.

Then it writes the report. The HTML file has no external assets, so it opens
from a downloaded workflow artifact as well as from target/sec/.

Exit status: 0, or 1 when a tool named by --fail-on reported anything, or 2
when a SARIF file is missing or unreadable (a scanner that crashed must not
read as a clean scan).
"""

from __future__ import annotations

import argparse
import datetime as dt
import html
import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path

SEVERITIES = ["critical", "high", "medium", "low", "info"]
LEVEL_SEVERITY = {"error": "high", "warning": "medium", "note": "low", "none": "info"}


@dataclass
class Finding:
    tool: str
    severity: str
    rule: str
    rule_name: str
    help_uri: str
    path: str
    line: int | None
    message: str
    detail: str


@dataclass
class ToolRun:
    tool: str
    version: str
    findings: list[Finding]
    error: str | None = None
    suppressed: int = 0


def severity_of(result: dict, rule: dict) -> str:
    score = (rule.get("properties") or {}).get("security-severity")
    if score is not None:
        try:
            s = float(score)
        except ValueError:
            s = -1
        if s >= 9:
            return "critical"
        if s >= 7:
            return "high"
        if s >= 4:
            return "medium"
        if s > 0:
            return "low"
    level = result.get("level") or (rule.get("defaultConfiguration") or {}).get("level") or "warning"
    return LEVEL_SEVERITY.get(level, "medium")


def relative_uri(uri: str, root: Path) -> str:
    if uri.startswith("file://"):
        uri = uri[len("file://") :]
    if os.path.isabs(uri):
        try:
            return str(Path(uri).resolve().relative_to(root))
        except ValueError:
            return uri
    return uri


def suppressed(result: dict) -> bool:
    """Whether a suppression is in force. SARIF: no status means accepted, and
    one that is rejected or under review counts against the others."""
    found = result.get("suppressions") or []
    return bool(found) and all(s.get("status", "accepted") == "accepted" for s in found)


def normalize(doc: dict, root: Path) -> int:
    """Rewrite one SARIF document in place (see the module docstring). Returns
    how many suppressed findings it took out."""
    taken_out = 0
    for run in doc.get("runs", []):
        tool = run["tool"]["driver"]["name"]
        if "results" in run:
            kept = [r for r in run["results"] if not suppressed(r)]
            taken_out += len(run["results"]) - len(kept)
            run["results"] = kept
        for result in run.get("results", []):
            for loc in result.get("locations", []):
                art = loc.get("physicalLocation", {}).get("artifactLocation")
                if art and "uri" in art:
                    art["uri"] = relative_uri(art["uri"], root)
            if tool == "cargo-deny":
                fp = result.get("partialFingerprints") or {}
                who = " ".join(v for v in (fp.get("cargo-deny/krate"), fp.get("cargo-deny/advisory-id")) if v)
                text = result.get("message", {}).get("text", "")
                if who and not text.startswith(who):
                    result["message"]["text"] = f"{who}: {text}"
    return taken_out


def read_run(doc: dict, tool: str) -> list[ToolRun]:
    """`tool` is the SARIF file's stem: drivers name themselves inconsistently
    ("Trivy", "Opengrep OSS"), and --fail-on / --expect use the file name."""
    runs = []
    for run in doc.get("runs", []):
        driver = run["tool"]["driver"]
        rules = {r["id"]: r for r in driver.get("rules", [])}
        # Rules from extensions (CodeQL packs) are indexed separately.
        for ext in run["tool"].get("extensions", []) or []:
            for r in ext.get("rules", []) or []:
                rules.setdefault(r["id"], r)
        findings = []
        for result in run.get("results", []):
            rule_id = result.get("ruleId") or (result.get("rule") or {}).get("id") or "?"
            rule = rules.get(rule_id, {})
            loc = (result.get("locations") or [{}])[0].get("physicalLocation", {})
            msg = result.get("message", {})
            text = msg.get("text") or ""
            findings.append(
                Finding(
                    tool=tool,
                    severity=severity_of(result, rule),
                    rule=rule_id,
                    rule_name=(rule.get("shortDescription") or {}).get("text") or rule.get("name") or "",
                    help_uri=rule.get("helpUri") or "",
                    path=loc.get("artifactLocation", {}).get("uri", ""),
                    line=(loc.get("region") or {}).get("startLine"),
                    message=headline(text) or rule_id,
                    detail=msg.get("markdown") or text,
                )
            )
        runs.append(ToolRun(tool=tool, version=driver.get("version") or driver.get("semanticVersion") or "", findings=findings))
    return runs


def headline(text: str) -> str:
    """One line for the table. Trivy spreads a finding over short lines
    ("Package: astro", "Installed Version: 5.1.0", ...), so join the first few."""
    lines = [ln.strip() for ln in text.strip().splitlines() if ln.strip()]
    line = " · ".join(lines[:4]) if lines and len(lines[0]) < 40 else (lines[0] if lines else "")
    return line if len(line) <= 240 else line[:239] + "…"


def counts(findings: list[Finding]) -> dict[str, int]:
    c = {s: 0 for s in SEVERITIES}
    for f in findings:
        c[f.severity] += 1
    return c


def summary_md(runs: list[ToolRun], html_name: str | None) -> str:
    lines = ["## Security scan", "", "| Tool | " + " | ".join(s.capitalize() for s in SEVERITIES) + " |", "|---|" + "---:|" * len(SEVERITIES)]
    for r in runs:
        if r.error:
            lines.append(f"| {r.tool} | did not run: {r.error} |" + " |" * (len(SEVERITIES) - 1))
            continue
        c = counts(r.findings)
        lines.append(f"| {r.tool} {r.version} | " + " | ".join(str(c[s]) for s in SEVERITIES) + " |")
    lines.append("")
    if html_name:
        lines.append(f"Every finding is in `{html_name}` in this run's `security-report` artifact, and in the repository's Security tab.")
    return "\n".join(lines) + "\n"


CSS = """
:root{--bg:#fff;--fg:#1d1d1f;--mute:#6b6b70;--line:#e4e4e7;--chip:#f4f4f5;
--critical:#9f1239;--high:#c2410c;--medium:#a16207;--low:#2563eb;--info:#6b7280}
@media (prefers-color-scheme:dark){:root{--bg:#141416;--fg:#ececef;--mute:#9a9aa1;--line:#2c2c31;--chip:#1f1f23}}
*{box-sizing:border-box}body{margin:0;font:13.5px/1.5 system-ui,-apple-system,sans-serif;background:var(--bg);color:var(--fg)}
main{max-width:1200px;margin:0 auto;padding:24px}
h1{font-size:20.5px;font-weight:600;margin:0 0 4px}.meta{color:var(--mute);margin-bottom:20px}
table{border-collapse:collapse;width:100%}th,td{text-align:left;padding:6px 10px;border-bottom:1px solid var(--line);vertical-align:top}
th{font-weight:600;color:var(--mute);font-size:12px}td.n,th.n{text-align:right;font-variant-numeric:tabular-nums}
.tools{margin-bottom:24px}.zero{color:var(--mute)}
.filters{display:flex;flex-wrap:wrap;gap:12px;align-items:center;margin:0 0 12px}
.filters label{display:flex;gap:4px;align-items:center}
input[type=search],select{font:inherit;padding:4px 8px;border:1px solid var(--line);border-radius:6px;background:var(--bg);color:var(--fg)}
input[type=search]{min-width:260px}
.sev{display:inline-block;min-width:64px;padding:1px 8px;border-radius:10px;font-size:12px;font-weight:600;color:#fff;text-align:center}
.sev.critical{background:var(--critical)}.sev.high{background:var(--high)}.sev.medium{background:var(--medium)}.sev.low{background:var(--low)}.sev.info{background:var(--info)}
code{font:12px ui-monospace,SFMono-Regular,Menlo,monospace;background:var(--chip);padding:1px 4px;border-radius:4px;word-break:break-all}
details summary{cursor:pointer}details pre{white-space:pre-wrap;font:12px ui-monospace,Menlo,monospace;background:var(--chip);padding:8px;border-radius:6px;max-height:320px;overflow:auto}
a{color:inherit}.err{color:var(--critical)}#shown{color:var(--mute)}
"""

JS = """
const rows=[...document.querySelectorAll('#findings tbody tr')];
const q=document.getElementById('q'),tool=document.getElementById('tool');
const sev=[...document.querySelectorAll('input[name=sev]')];
function apply(){const t=q.value.toLowerCase(),tl=tool.value,on=new Set(sev.filter(s=>s.checked).map(s=>s.value));let n=0;
for(const r of rows){const show=on.has(r.dataset.sev)&&(!tl||r.dataset.tool===tl)&&(!t||r.textContent.toLowerCase().includes(t));r.hidden=!show;if(show)n++}
document.getElementById('shown').textContent=n+' of '+rows.length+' shown'}
[q,tool,...sev].forEach(e=>e.addEventListener('input',apply));apply();
"""


def render_html(runs: list[ToolRun], blob_url: str | None, title_ref: str) -> str:
    e = html.escape
    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    out = [f"<!DOCTYPE html><html lang=en><head><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'>"
           f"<title>Security scan · {e(title_ref)}</title><style>{CSS}</style></head><body><main>"]
    out.append(f"<h1>Security scan</h1><div class=meta>{e(title_ref)} · {now}</div>")

    out.append("<table class=tools><thead><tr><th>Tool</th><th>Version</th>" + "".join(f"<th class=n>{s.capitalize()}</th>" for s in SEVERITIES) + "</tr></thead><tbody>")
    for r in runs:
        if r.error:
            out.append(f"<tr><td>{e(r.tool)}</td><td colspan={len(SEVERITIES) + 1} class=err>did not run: {e(r.error)}</td></tr>")
            continue
        c = counts(r.findings)
        cells = "".join(f"<td class='n{' zero' if c[s] == 0 else ''}'>{c[s]}</td>" for s in SEVERITIES)
        out.append(f"<tr><td>{e(r.tool)}</td><td>{e(r.version)}</td>{cells}</tr>")
    out.append("</tbody></table>")

    tools = sorted({r.tool for r in runs if not r.error})
    out.append("<div class=filters><input id=q type=search placeholder='Filter by rule, file or text'>"
               "<select id=tool><option value=''>All tools</option>" + "".join(f"<option>{e(t)}</option>" for t in tools) + "</select>"
               + "".join(f"<label><input type=checkbox name=sev value={s} {'checked' if s != 'info' else ''}>{s.capitalize()}</label>" for s in SEVERITIES)
               + "<span id=shown></span></div>")

    rank = {s: i for i, s in enumerate(SEVERITIES)}
    findings = sorted((f for r in runs for f in r.findings), key=lambda f: (rank[f.severity], f.tool, f.path, f.line or 0))
    out.append("<table id=findings><thead><tr><th>Severity</th><th>Tool</th><th>Rule</th><th>Where</th><th>Finding</th></tr></thead><tbody>")
    for f in findings:
        where = f"{f.path}:{f.line}" if f.line else f.path
        if blob_url and f.path and not f.path.startswith("/"):
            href = f"{blob_url}/{f.path}" + (f"#L{f.line}" if f.line else "")
            where_html = f"<a href='{e(href)}'><code>{e(where)}</code></a>"
        else:
            where_html = f"<code>{e(where)}</code>"
        rule_html = f"<a href='{e(f.help_uri)}'>{e(f.rule)}</a>" if f.help_uri else e(f.rule)
        if f.rule_name and f.rule_name != f.rule:
            rule_html += f"<br><span class=zero>{e(f.rule_name)}</span>"
        detail = f.detail.strip()
        body = e(f.message)
        if detail and detail != f.message:
            body = f"<details><summary>{e(f.message)}</summary><pre>{e(detail)}</pre></details>"
        out.append(f"<tr data-sev={f.severity} data-tool='{e(f.tool)}'><td><span class='sev {f.severity}'>{f.severity}</span></td>"
                   f"<td>{e(f.tool)}</td><td>{rule_html}</td><td>{where_html}</td><td>{body}</td></tr>")
    out.append(f"</tbody></table></main><script>{JS}</script></body></html>")
    return "".join(out)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("sarif_dir", type=Path)
    ap.add_argument("--root", type=Path, required=True)
    ap.add_argument("--html", type=Path)
    ap.add_argument("--summary", type=Path)
    ap.add_argument("--blob-url")
    ap.add_argument("--ref", default="", help="what was scanned, for the report title")
    ap.add_argument("--expect", action="append", default=[], help="a tool whose SARIF file must exist (<tool>.sarif)")
    ap.add_argument("--tool-version", action="append", default=[], metavar="TOOL=VERSION",
                    help="show this version instead of the one in the SARIF (Betterleaks reports Gitleaks' 8.x)")
    ap.add_argument("--fail-on", action="append", default=[], help="exit 1 if this tool reported anything")
    args = ap.parse_args()
    root = args.root.resolve()

    runs: list[ToolRun] = []
    broken = False
    files = {p.stem: p for p in sorted(args.sarif_dir.glob("*.sarif"))}
    for name in args.expect:
        if name not in files:
            runs.append(ToolRun(tool=name, version="", findings=[], error="no SARIF output"))
            broken = True
    for name, path in files.items():
        try:
            doc = json.loads(path.read_text())
            taken_out = normalize(doc, root)
            path.write_text(json.dumps(doc, indent=1))
            of_tool = read_run(doc, name)
            if of_tool:
                of_tool[0].suppressed = taken_out
            runs.extend(of_tool)
        except (OSError, ValueError, KeyError) as err:
            runs.append(ToolRun(tool=name, version="", findings=[], error=f"unreadable SARIF ({err})"))
            broken = True

    versions = dict(v.split("=", 1) for v in args.tool_version)
    for r in runs:
        r.version = versions.get(r.tool, r.version)
    runs.sort(key=lambda r: r.tool)
    if args.html:
        args.html.write_text(render_html(runs, args.blob_url, args.ref))
    if args.summary:
        args.summary.write_text(summary_md(runs, args.html.name if args.html else None))

    for r in runs:
        c = counts(r.findings)
        state = f"did not run: {r.error}" if r.error else ", ".join(f"{c[s]} {s}" for s in SEVERITIES if c[s]) or "no findings"
        left_out = f" ({r.suppressed} suppressed, left out)" if r.suppressed else ""
        print(f"{r.tool:12} {state}{left_out}")
    if broken:
        return 2
    failing = [r.tool for r in runs if r.tool in args.fail_on and r.findings]
    if failing:
        print(f"error: {', '.join(failing)} reported findings; these block the merge", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
