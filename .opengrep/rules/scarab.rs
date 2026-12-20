// Test cases for scarab.yaml: `just check sec-rules` runs `opengrep --test`.
// This file is never compiled.

fn tls() {
    // ruleid: tls-verification-disabled
    let c = reqwest::Client::builder().danger_accept_invalid_certs(true);
    // ruleid: tls-verification-disabled
    let c = reqwest::Client::builder().danger_accept_invalid_hostnames(true);
    // ok: tls-verification-disabled
    let c = reqwest::Client::builder().danger_accept_invalid_certs(false);
}

fn shell(cmd: &str, name: &str) {
    // ruleid: shell-c-with-non-literal-command
    api.exec(pod, ["sh", "-c", cmd], &params);
    // ruleid: shell-c-with-non-literal-command
    api.exec(pod, ["/bin/bash", "-c", &format!("echo {name}")], &params);
    // ruleid: shell-c-with-non-literal-command
    Command::new("sh").arg("-c").arg(format!("ls {name}"));
    // ok: shell-c-with-non-literal-command
    api.exec(pod, ["sh", "-c", "exit 0"], &params);
    // ok: shell-c-with-non-literal-command
    Command::new("sh").arg("-c").arg("echo \"$NAME\"").env("NAME", name);
    // ok: shell-c-with-non-literal-command
    api.exec(pod, ["python3", "-c", cmd], &params);
}

fn compare(signature: &[u8], expected: &[u8], token: &str, presented: &str) {
    // ruleid: secret-compared-with-eq
    if signature == expected {}
    // ruleid: secret-compared-with-eq
    if token != presented {}
    // ruleid: secret-compared-with-eq
    if req.api_token == stored.api_token {}
    // ok: secret-compared-with-eq
    if token.len() == 0 {}
    // ok: secret-compared-with-eq
    if token_kind == TokenKind::Bearer {}
    // ok: secret-compared-with-eq
    if token == "" {}
    // ok: secret-compared-with-eq
    if image_digest == digest {}
}
