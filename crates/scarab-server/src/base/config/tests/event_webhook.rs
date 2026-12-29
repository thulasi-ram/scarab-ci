use crate::base::config::EventWebhook;

const KEY: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
const KEY_BYTES: &str = "MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
const HOOK: &str = "https://hooks.acme.example/in/t0ken";

fn read(address: &str, key: &str, more: (&str, &str)) -> Result<Option<EventWebhook>, String> {
    let env = |name: &str| match name {
        "SCARAB_EVENTS_WEBHOOK_URL" => Some(address.to_string()),
        "SCARAB_EVENTS_WEBHOOK_SECRET" => Some(key.to_string()),
        name if name == more.0 => Some(more.1.to_string()),
        _ => None,
    };
    EventWebhook::from_env(&env).map_err(|e| e.to_string())
}

/// Kills: events sent in the clear over the internet, unsigned, or signed with
/// a key that a mistake made short; a refusal that prints the address's path
/// or the key.
#[test]
fn a_webhook_that_cannot_be_trusted_stops_the_start() {
    let none = ("", "");
    let three = format!("{KEY},{KEY},{KEY}");
    let name = "SCARAB_EVENTS_WEBHOOK_NAME";
    let start = "SCARAB_EVENTS_WEBHOOK_START_FROM";
    for (address, key, more) in [
        ("http://hooks.acme.example/in/t0ken", KEY, none),
        ("http://hooks.svc.acme.example/in/t0ken", KEY, none),
        ("ftp://hooks.acme.example/in/t0ken", KEY, none),
        ("https://bot:t0ken@hooks.acme.example/", KEY, none),
        ("hooks.acme.example/in/t0ken", KEY, none),
        (HOOK, "", none),
        (HOOK, KEY_BYTES, none),
        (HOOK, "whsec_dG9vIHNob3J0", none),
        (HOOK, three.as_str(), none),
        (HOOK, KEY, (name, "a.b")),
        (HOOK, KEY, (start, "yesterday")),
    ] {
        let refused = read(address, key, more).expect_err(address);
        for secret in ["t0ken", KEY_BYTES, "dG9vIHNob3J0"] {
            assert!(!refused.contains(secret), "{refused}");
        }
    }
    for inside in [
        "http://events.tools.svc:8080/in",
        "http://events.tools.svc.cluster.local/in",
        "http://127.0.0.1:9000/in",
        "http://[::1]:9000/in",
    ] {
        read(inside, KEY, none).expect(inside).expect("on");
    }
}

/// Kills: a key or the address's path in the startup report or a `Debug`
/// print, and a key that is left when the address goes taken for a mistake.
#[test]
fn a_webhook_shows_its_host_and_no_address_turns_it_off() {
    let webhook = read(HOOK, &format!("{KEY}, {KEY}"), ("", ""))
        .unwrap()
        .unwrap();
    let (name, keys) = (webhook.name.as_str(), webhook.keys.len());
    assert_eq!((name, keys, webhook.from_beginning), ("webhook", 2, false));
    let report = EventWebhook::report(Some(&webhook));
    assert!(report.contains("hooks.acme.example"), "{report}");
    for shown in [report, format!("{webhook:?}")] {
        for secret in ["t0ken", KEY_BYTES] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
    assert_eq!(read("", KEY, ("", "")).unwrap(), None);
}
