// Every call is a POST with a JSON body. `hall` is null for this hall, or the
// name of a branch, in which case the server relays the call over the
// branch's own link.

export class ApiError extends Error {
  status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

export type Hall = string | null

export function url(hall: Hall, kind: "api" | "cross", cmd: string): string {
  const root = hall === null ? "/_hall" : `/_hall/b/${encodeURIComponent(hall)}`
  return `${root}/${kind}/${cmd}`
}

/** A byte route of a hall's own files (uploads, downloads). */
export function filesUrl(hall: Hall, rest: string): string {
  const root = hall === null ? "/_hall" : `/_hall/b/${encodeURIComponent(hall)}`
  return `${root}/files/${rest}`
}
export const downloadUrl = (hall: Hall, xferId: string) =>
  filesUrl(hall, `download/${encodeURIComponent(xferId)}`)

async function send<T>(
  method: "GET" | "POST",
  path: string,
  body?: unknown
): Promise<T> {
  const res = await fetch(path, {
    method,
    credentials: "same-origin",
    headers: body === undefined ? {} : { "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await res.text()
  let data: unknown = null
  try {
    data = text ? JSON.parse(text) : null
  } catch {
    data = text
  }
  if (!res.ok) {
    const d = data as { message?: string; error?: string } | string | null
    const msg =
      typeof d === "string"
        ? d
        : (d?.message ?? d?.error ?? `请求失败（${res.status}）`)
    throw new ApiError(res.status, msg)
  }
  return data as T
}

export const call = <T = unknown>(
  hall: Hall,
  kind: "api" | "cross",
  cmd: string,
  body: unknown = {}
) => send<T>("POST", url(hall, kind, cmd), body)

export const primaryAssistant = (branch: Hall) =>
  send<{ name: string | null }>("POST", "/_hall/gateway/primary_assistant", { branch })

export const login = (password: string) =>
  send("POST", "/_hall/auth/login", { password })
export const loginInfo = (branchId: string | null) =>
  send<{ name: string; number: string | null }>(
    "GET",
    branchId ? `/_hall/auth/login_info/${encodeURIComponent(branchId)}` : "/_hall/auth/login_info"
  )
export const logout = () => send("POST", "/_hall/auth/logout", {})
export const me = () => send<Me>("GET", "/_hall/auth/me")
export const branches = () => send<Branches>("GET", "/_hall/gateway/branches")
/** The cookie value that means "this hall's own Codeg". */
export const LOCAL_CODEG = "@local"
export const openCodeg = (branch: string) =>
  send<{ url: string }>("POST", "/_hall/gateway/open", { branch })

export type Me = {
  hall: { name: string; role: string } | null
  branch: string | null
}
export type BranchRow = {
  hallId: string
  name: string
  enabled: boolean
  online: boolean
}
/** Where an agent session opens in Codeg (answer of `cross/codeg_session`). */
export type CodegLink = {
  deepLink: string | null
  webPath: string | null
  state:
    | "ready"
    | "not_configured"
    | "unknown_session"
    | "unreachable"
    | "unsupported_agent"
    | "bad_session_id"
  reason: string
}
export type Branches = {
  self: { name: string; role: string } | null
  /** This hall has a Codeg web server of its own to enter. */
  localCodeg?: boolean
  branches: BranchRow[]
}
