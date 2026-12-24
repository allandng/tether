// A readable default for "This device's name": it is what `tetherd devices`
// lists when deciding which pairing to revoke, where "ctl-x7k2p9" says nothing.

import { isIos } from "./pwa";

export function defaultDeviceName(nav: { userAgent: string; maxTouchPoints: number }): string {
  const ua = nav.userAgent;
  const device = isIos(nav)
    ? /iPhone|iPod/.test(ua)
      ? "iPhone"
      : "iPad"
    : /Android/.test(ua)
      ? "Android"
      : /CrOS/.test(ua)
        ? "Chromebook"
        : /Macintosh/.test(ua)
          ? "Mac"
          : /Windows/.test(ua)
            ? "Windows"
            : /Linux/.test(ua)
              ? "Linux"
              : "";
  // Order matters: Edge and Chrome also say Safari, Edge also says Chrome.
  const browser = /Edg(e|A|iOS)?\//.test(ua)
    ? "Edge"
    : /Firefox\/|FxiOS\//.test(ua)
      ? "Firefox"
      : /Chrome\/|CriOS\//.test(ua)
        ? "Chrome"
        : /Safari\//.test(ua)
          ? "Safari"
          : "Browser";
  return device ? `${browser} on ${device}` : browser;
}
