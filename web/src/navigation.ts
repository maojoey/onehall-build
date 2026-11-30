/** Only resume an on-origin Codeg page, never an arbitrary login redirect. */
export function codegReturn(search: string, origin: string): string | null {
  const raw = new URLSearchParams(search).get("returnTo")
  if (!raw || !raw.startsWith("/") || raw.startsWith("//")) return null
  try {
    const url = new URL(raw, origin)
    if (url.origin !== origin || url.pathname === "/_hall" || url.pathname.startsWith("/_hall/")) return null
    return url.pathname + url.search + url.hash
  } catch { return null }
}
