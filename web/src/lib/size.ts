const UNIT: Record<string, string> = { k: "KB", m: "MB", g: "GB" };

/** An nginx size such as `600m`, with its unit spelled out: "600 MB". */
export function sizeText(size: string): string {
  const match = /^(\d+)([kmg])$/i.exec(size);
  return match ? `${match[1]} ${UNIT[match[2].toLowerCase()]}` : size;
}
