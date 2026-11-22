import { detectEnvironment } from "@/lib/transport/detect"
import { getActiveBackendKey, getShellTransport } from "@/lib/transport"
import { createHallMembersClient } from "./members"

/** Who answers a member's actions when an intake rule starts the work. */
export type IntakeTier = "read_only" | "workspace" | "all"
export const INTAKE_TIERS: IntakeTier[] = ["read_only", "workspace", "all"]

export interface IntakeWorkspace {
  memberId: string
  name: string
}
export interface IntakeRule {
  grantId: string
  issuerId: string
  issuerName: string
  tier: IntakeTier
  autoStart: boolean
  rules: string
  maxRunning: number
  enabled: boolean
  revision: number
  /** The sender may read this computer's own sessions in these workspaces. */
  readOwnerSessions: boolean
  workspaces: IntakeWorkspace[]
}
export interface IntakeRuleSave {
  issuerId: string
  /** 0 creates the rule. */
  expectedRevision: number
  tier: IntakeTier
  autoStart: boolean
  rules: string
  maxRunning: number
  enabled: boolean
  readOwnerSessions: boolean
  workspaces: IntakeWorkspace[]
}
export interface IntakeRun {
  issuerId: string
  dispatchId: string
  title: string
  grantRevision: number
  tier: string
  taskId: string | null
  state: "accepted" | "approved" | "started" | "manual" | "rejected" | "failed"
  reason: string
  updatedAt: string
}
export interface IntakeSender {
  issuerId: string
  name: string
  enabled: boolean
  revision: number
}
/** A headquarters this branch fetches work from. */
export interface PullSource {
  issuerId: string
  baseUrl: string
  branchId: string
  enabled: boolean
}
export interface IntakeOverview {
  grants: IntakeRule[]
  runs: IntakeRun[]
  senders: IntakeSender[]
}

/** A workspace name the backend accepts: ASCII letters, digits, `.`, `_`, `-`. */
export function isWorkspaceName(name: string) {
  return /^[A-Za-z0-9_.-]{1,64}$/.test(name)
}

/** A starting name for a member; Chinese names fall back to an id prefix. */
export function suggestWorkspaceName(memberName: string, memberId: string) {
  const ascii = memberName
    .trim()
    .replace(/\s+/g, "-")
    .replace(/[^A-Za-z0-9_.-]/g, "")
    .slice(0, 64)
  return ascii || `ws-${memberId.slice(0, 8)}`
}

/** Rules belong to this computer; remote windows never edit them. */
export function localIntakeClient() {
  if (detectEnvironment() !== "tauri" || getActiveBackendKey() !== "local")
    return null
  const shell = getShellTransport()
  const members = createHallMembersClient(shell)
  const call = <T>(request: Record<string, unknown>) =>
    shell.call<T>("hall_dispatch_local", { request })
  return {
    overview: () => call<IntakeOverview>({ action: "list_grants" }),
    members: members.list,
    save: (grant: IntakeRuleSave) =>
      call<IntakeRule>({ action: "save_grant", grant }),
    sources: () => call<PullSource[]>({ action: "list_pull_sources" }),
    trustHeadquarters: (name: string) =>
      call<{ issuerId: string }>({ action: "trust_headquarters", name }),
    connect: (input: {
      issuerId: string
      baseUrl: string
      path: string
      acknowledgeTrustedTransport: boolean
    }) => call<PullSource>({ action: "import_pull_source", ...input }),
  }
}
export type LocalIntakeClient = NonNullable<
  ReturnType<typeof localIntakeClient>
>
