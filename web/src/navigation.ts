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

// Keep the one-time handoff fragment until the destination has exchanged it.
export function sessionDestination(entry: string, path: string, base: string): string {
  const gateway = new URL(entry, base)
  const workspace = new URL(path, gateway.origin)
  if (workspace.origin !== gateway.origin || workspace.pathname !== "/workspace") {
    throw new Error("会话地址无效")
  }
  if (gateway.pathname === "/_hall/auth/handoff") {
    gateway.search = workspace.search
    return gateway.href
  }
  return workspace.href
}
