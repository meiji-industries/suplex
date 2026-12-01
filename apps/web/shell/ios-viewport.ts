type Device = { userAgent: string; maxTouchPoints: number };

/** iPhone, iPod, and iPad, including iPadOS, which reports a Mac user agent but has a touch screen. */
export function isIosDevice({ userAgent, maxTouchPoints }: Device): boolean {
  return /\b(iPhone|iPad|iPod)\b/.test(userAgent) || (/\bMacintosh\b/.test(userAgent) && maxTouchPoints > 1);
}

/**
 * iOS zooms the page when a field with text under 16px gets focus. Form fields use 14px text, so on iOS the
 * viewport gets `maximum-scale=1`, which stops that zoom. iOS still lets the user pinch to zoom. Other
 * platforms keep the viewport unchanged, because there `maximum-scale=1` stops pinch zoom.
 */
export function installIosViewport(doc: Document = document, device: Device = navigator): void {
  if (!isIosDevice(device)) return;
  const meta = doc.querySelector<HTMLMetaElement>('meta[name="viewport"]');
  if (!meta || /maximum-scale/.test(meta.content)) return;
  meta.content = `${meta.content}, maximum-scale=1`;
}
