// @vitest-environment happy-dom
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, test } from "vitest";

import { Combobox, ComboboxInput } from "../components/ui/combobox.js";
import { Input } from "../components/ui/input.js";
import { InputGroup, InputGroupInput, InputGroupTextarea } from "../components/ui/input-group.js";
import { Textarea } from "../components/ui/textarea.js";
import { installIosViewport, isIosDevice } from "../shell/ios-viewport.js";

/** The font-size classes of the element with `data-slot` set to `slot`, without the file button's `file:` classes. */
function textSizes(html: string, slot: string): string[] {
  const host = document.createElement("div");
  host.innerHTML = html;
  const element = host.querySelector(`[data-slot="${slot}"]`);
  if (!element) throw new Error(`no ${slot} in ${html}`);
  return element.className.split(/\s+/).filter(token => !token.startsWith("file:") && /(^|:)text-(xs|sm|base|lg|\d?xl)$/.test(token));
}

describe("form fields use 14px text at every width", () => {
  test.each([
    ["Input default", <Input />, "input"],
    ["Input sm", <Input size="sm" />, "input"],
    ["Textarea", <Textarea />, "textarea"],
    ["InputGroupInput", <InputGroup><InputGroupInput /></InputGroup>, "input-group-control"],
    ["InputGroupTextarea", <InputGroup><InputGroupTextarea /></InputGroup>, "input-group-control"],
    ["ComboboxInput", <Combobox items={[]}><ComboboxInput /></Combobox>, "input-group-control"],
  ])("%s", (_name, element, slot) => {
    expect(textSizes(renderToStaticMarkup(element), slot)).toEqual(["text-sm"]);
  });
});

const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const IPAD = "Mozilla/5.0 (iPad; CPU OS 16_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.0 Mobile/15E148 Safari/604.1";
const MAC = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
const ANDROID = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36";
const WINDOWS = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const VIEWPORT = "width=device-width, initial-scale=1";

describe("iOS viewport", () => {
  afterEach(() => { document.head.replaceChildren(); });

  function viewportAfterInstall(userAgent: string, maxTouchPoints: number): string {
    document.head.innerHTML = `<meta name="viewport" content="${VIEWPORT}">`;
    installIosViewport(document, { userAgent, maxTouchPoints });
    return document.querySelector<HTMLMetaElement>('meta[name="viewport"]')!.content;
  }

  test("iPhone, iPad, and iPadOS with a Mac user agent stop focus zoom", () => {
    expect(viewportAfterInstall(IPHONE, 5)).toBe(`${VIEWPORT}, maximum-scale=1`);
    expect(viewportAfterInstall(IPAD, 5)).toBe(`${VIEWPORT}, maximum-scale=1`);
    expect(viewportAfterInstall(MAC, 5)).toBe(`${VIEWPORT}, maximum-scale=1`);
  });

  test("Android and desktop keep the viewport, so pinch zoom stays available", () => {
    expect(viewportAfterInstall(ANDROID, 5)).toBe(VIEWPORT);
    expect(viewportAfterInstall(MAC, 0)).toBe(VIEWPORT);
    expect(viewportAfterInstall(WINDOWS, 0)).toBe(VIEWPORT);
    expect(viewportAfterInstall(WINDOWS, 10)).toBe(VIEWPORT);
  });

  test("a second install does not add the value again", () => {
    document.head.innerHTML = `<meta name="viewport" content="${VIEWPORT}">`;
    installIosViewport(document, { userAgent: IPHONE, maxTouchPoints: 5 });
    installIosViewport(document, { userAgent: IPHONE, maxTouchPoints: 5 });
    expect(document.querySelector<HTMLMetaElement>('meta[name="viewport"]')!.content).toBe(`${VIEWPORT}, maximum-scale=1`);
  });

  test("detects iOS only", () => {
    expect(isIosDevice({ userAgent: IPHONE, maxTouchPoints: 5 })).toBe(true);
    expect(isIosDevice({ userAgent: ANDROID, maxTouchPoints: 5 })).toBe(false);
  });
});
