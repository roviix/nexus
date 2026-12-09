import { beforeEach, describe, expect, it } from "vitest";
import { readRemembered, writeRemembered } from "./rememberTab";

describe("rememberTab", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("reads back a valid stored value and ignores unknown ones", () => {
    const isTab = (v: string): v is "a" | "b" => v === "a" || v === "b";
    expect(readRemembered("test.tab", isTab)).toBeNull();

    writeRemembered("test.tab", "b");
    expect(readRemembered("test.tab", isTab)).toBe("b");

    localStorage.setItem("test.tab", "removed-tab");
    expect(readRemembered("test.tab", isTab)).toBeNull();
  });
});
