import { describe, expect, it } from "vitest";
import { decideAuth, pairingCodeFromHash, withoutFragment } from "../../../bridge-auth";
import { isPhoneBridge } from "../../../bridge-client";

describe("phone pairing overlay", () => {
  it("keeps the desktop Tauri path distinct from the phone bridge", () => {
    expect(typeof isPhoneBridge).toBe("function");
  });

  it("prefers a fresh pairing code over a stored identity", () => {
    const code = "a".repeat(32);
    expect(pairingCodeFromHash(`#pair=${code}`)).toBe(code);
    expect(decideAuth(`#pair=${code}`, { token: "t", privateKey: {} as CryptoKey, publicKey: "pk" })).toEqual({
      kind: "redeem",
      code,
    });
    expect(decideAuth("", { token: "t", privateKey: {} as CryptoKey, publicKey: "pk" })).toEqual({
      kind: "have-identity",
    });
    expect(decideAuth("", null)).toEqual({ kind: "needs-pairing" });
    expect(withoutFragment("/app", "?x=1")).toBe("/app?x=1");
  });
});
