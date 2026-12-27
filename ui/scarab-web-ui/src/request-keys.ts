// The `Idempotency-Key` of what a dialog sends, for the requests that must not
// act twice when an answer is lost: starting a run, creating an API token.

/** The idempotency keys of one dialog's requests: the same request gets the
 * key it had, so sending it again after a lost answer does nothing twice, and
 * a request the form was changed for gets a key of its own. */
export function requestKeys<Body>(random: () => string = randomKey): (body: Body) => string {
  const keys = new Map<string, string>();
  return (body) => {
    const request = JSON.stringify(body);
    const key = keys.get(request) ?? random();
    keys.set(request, key);
    return key;
  };
}

/** 128 random bits in hex. `crypto.randomUUID` does not exist on a page
 * served over plain http; `getRandomValues` does. */
function randomKey(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}
