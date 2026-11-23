import { detectEnvironment } from "@/lib/transport/detect"
import { getShellTransport, getTransport } from "@/lib/transport"
import type { HallBranchSummary } from "./branches"

/** Whether this headquarters' sessions may send work to branches, and which. */
export interface PeerStatus {
  enabled: boolean
  /** Conversation ids that were allowed one by one. */
  sessions: number[]
}

/** Talks to the backend this window is on: this computer or a headquarters
 *  server, where the owner's login decides. */
export function peerClient(headquartersConnectionId: number | null) {
  const call = <T>(command: string, args: Record<string, unknown> = {}) =>
    getTransport().call<T>(command, args)
  const desktop = detectEnvironment() === "tauri"
  return {
    status: () => call<PeerStatus>("hall_peer_status"),
    enable: (enabled: boolean) =>
      call<PeerStatus>("hall_peer_enable", { enabled }),
    allowSession: (conversationId: number, allowed: boolean) =>
      call<PeerStatus>("hall_peer_allow_session", { conversationId, allowed }),
    branches: () => call<HallBranchSummary[]>("hall_list_branches"),
    /** A branch with no address: it connects with a file and pulls work. */
    addBranch: (name: string) =>
      call<HallBranchSummary>("hall_register_branch", { input: { name } }),
    /** Desktop only: the secret goes from headquarters straight to the file. */
    saveConnectionFile: desktop
      ? (branchId: string, path: string) =>
          getShellTransport().call<{ branchId: string; saved: boolean }>(
            "hall_save_pull_connection",
            { headquartersConnectionId, branchId, path }
          )
      : null,
  }
}
export type PeerClient = ReturnType<typeof peerClient>
