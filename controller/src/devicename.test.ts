import { describe, expect, it } from "vitest";
import { defaultDeviceName } from "./devicename";

const name = (userAgent: string, maxTouchPoints = 0) => defaultDeviceName({ userAgent, maxTouchPoints });
const MAC = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const WIN = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko)";

describe("defaultDeviceName", () => {
  it("names the browser and the device", () => {
    expect(name(`${MAC} Version/18.0 Safari/605.1.15`)).toBe("Safari on Mac");
    expect(name(`${MAC} Version/18.0 Safari/605.1.15`, 5)).toBe("Safari on iPad"); // iPadOS poses as a Mac
    expect(name(`${WIN} Chrome/140.0 Safari/537.36`)).toBe("Chrome on Windows");
    expect(name(`${WIN} Chrome/140.0 Safari/537.36 Edg/140.0`)).toBe("Edge on Windows");
    expect(
      name("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/140 Mobile Safari/604.1"),
    ).toBe("Chrome on iPhone");
    expect(name("Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0")).toBe("Firefox on Linux");
    expect(name("something else")).toBe("Browser");
  });
});
