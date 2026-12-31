// What the secret box says about a value: its size, and an ending that was
// probably pasted by accident.
import { describe, expect, it } from "vitest";
import { endsInSpace, secretSize } from "./components/SecretInput";

const KEY = "-----BEGIN KEY-----\nabc\n-----END KEY-----\n";

describe("a secret value", () => {
  it("is measured in characters and lines, a final line break starting none", () => {
    expect(secretSize("a")).toBe("1 character");
    expect(secretSize("hunter2")).toBe("7 characters");
    expect(secretSize("hunter2\n")).toBe("8 characters");
    expect(secretSize(KEY)).toBe(`${KEY.length} characters · 3 lines`);
  });

  it("warns about space after one line, not after a key file", () => {
    expect(endsInSpace("hunter2")).toBeNull();
    expect(endsInSpace("hunter2 ")).toBe("a space");
    expect(endsInSpace("hunter2\r\n")).toBe("a line break");
    expect(endsInSpace(KEY)).toBeNull();
  });
});
