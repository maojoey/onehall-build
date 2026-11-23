"use client"
import { useCallback, useEffect, useId, useRef, useState } from "react"
import { useTranslations } from "next-intl"
import { listAllConversations } from "@/lib/api"
import { peerClient, type PeerClient, type PeerStatus } from "@/lib/hall/peer"
import type { HallBranchSummary } from "@/lib/hall/branches"
import { useRemoteConnection } from "@/contexts/remote-connection-context"
import { toErrorMessage } from "@/lib/app-error"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"

export interface PeerSessionChoice {
  id: number
  title: string
}
type SessionLister = () => Promise<PeerSessionChoice[]>

async function recentSessions(): Promise<PeerSessionChoice[]> {
  const rows = await listAllConversations({ sort_by: "updated_at" })
  return rows
    .filter((c) => c.kind === "regular")
    .slice(0, 50)
    .map((c) => ({ id: c.id, title: c.title?.trim() || `#${c.id}` }))
}

export function PeerDispatch({
  client: provided,
  sessions = recentSessions,
}: {
  client?: PeerClient
  sessions?: SessionLister
}) {
  const remote = useRemoteConnection()?.connection
  const [client] = useState(() => provided ?? peerClient(remote?.id ?? null))
  return <PeerBody client={client} sessions={sessions} />
}

function PeerBody({
  client,
  sessions,
}: {
  client: PeerClient
  sessions: SessionLister
}) {
  const t = useTranslations("Hall.peerDispatch")
  const id = useId()
  const [status, setStatus] = useState<PeerStatus | null>(null)
  const [choices, setChoices] = useState<PeerSessionChoice[]>([])
  const [pick, setPick] = useState("")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const epoch = useRef(0)
  const load = useCallback(async () => {
    const generation = ++epoch.current
    setError(null)
    try {
      const [next, list] = await Promise.all([client.status(), sessions()])
      if (generation === epoch.current) {
        setStatus(next)
        setChoices(list)
      }
    } catch (e) {
      if (generation === epoch.current) setError(toErrorMessage(e))
    }
  }, [client, sessions])
  useEffect(() => {
    const generation = epoch
    void load()
    return () => {
      generation.current++
    }
  }, [load])
  async function run(action: () => Promise<PeerStatus>) {
    if (busy) return
    setBusy(true)
    setError(null)
    try {
      setStatus(await action())
    } catch (e) {
      setError(toErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  const allowed = new Set(status?.sessions ?? [])
  const title = (n: number) =>
    choices.find((c) => c.id === n)?.title ?? t("unknownSession", { id: n })
  const addable = choices.filter((c) => !allowed.has(c.id))
  return (
    <section className="h-full space-y-4 overflow-auto p-4">
      <p className="text-sm text-muted-foreground">{t("hint")}</p>
      {error && <p role="alert">{error}</p>}
      {status && (
        <>
          <div className="flex items-start gap-2">
            <input
              id={`${id}-on`}
              type="checkbox"
              checked={status.enabled}
              disabled={busy}
              onChange={(e) => void run(() => client.enable(e.target.checked))}
            />
            <Label htmlFor={`${id}-on`} className="block">
              <span className="font-medium">{t("enable")}</span>
              <span className="block text-sm text-muted-foreground">
                {t("enableDetail")}
              </span>
            </Label>
          </div>
          <fieldset className="space-y-2" disabled={!status.enabled}>
            <legend className="text-sm font-medium">{t("sessions")}</legend>
            {status.sessions.length === 0 && (
              <p className="text-sm text-muted-foreground">{t("noSessions")}</p>
            )}
            <ul className="space-y-1 text-sm">
              {status.sessions.map((n) => (
                <li
                  key={n}
                  className="flex items-center justify-between gap-2 rounded-md border px-3 py-2"
                >
                  <span>{title(n)}</span>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy}
                    onClick={() =>
                      void run(() => client.allowSession(n, false))
                    }
                  >
                    {t("revoke")}
                  </Button>
                </li>
              ))}
            </ul>
            <div className="flex items-center gap-2">
              <select
                aria-label={t("pick")}
                className="h-8 max-w-72 rounded-md border bg-background px-2 text-sm"
                value={pick}
                disabled={busy}
                onChange={(e) => setPick(e.target.value)}
              >
                <option value="">{t("pick")}</option>
                {addable.map((c) => (
                  <option key={c.id} value={String(c.id)}>
                    {c.title}
                  </option>
                ))}
              </select>
              <Button
                size="sm"
                disabled={busy || !pick}
                onClick={() => {
                  const n = Number(pick)
                  setPick("")
                  void run(() => client.allowSession(n, true))
                }}
              >
                {t("allow")}
              </Button>
            </div>
            <p className="text-sm text-muted-foreground">{t("reconnect")}</p>
          </fieldset>
        </>
      )}
      <BranchFiles client={client} />
    </section>
  )
}

/** Headquarters' half of connecting a branch: one file per branch, carried
 *  over by hand and opened on the branch. */
function BranchFiles({ client }: { client: PeerClient }) {
  const t = useTranslations("Hall.peerDispatch")
  const [branches, setBranches] = useState<HallBranchSummary[] | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [message, setMessage] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [newName, setNewName] = useState("")
  useEffect(() => {
    let live = true
    client
      .branches()
      .then((list) => live && setBranches(list))
      .catch(() => live && setBranches([]))
    return () => {
      live = false
    }
  }, [client])
  const save = client.saveConnectionFile
  async function make(branch: HallBranchSummary) {
    if (!save || busy) return
    setError(null)
    setMessage(null)
    const { save: pick } = await import("@tauri-apps/plugin-dialog")
    const path = await pick({
      defaultPath: `${branch.name.replace(/[^A-Za-z0-9_.-]+/g, "-")}.onehall`,
    })
    if (typeof path !== "string") return
    setBusy(branch.id)
    try {
      await save(branch.id, path)
      setMessage(t("fileSaved", { name: branch.name }))
    } catch (e) {
      setError(toErrorMessage(e))
    } finally {
      setBusy(null)
    }
  }
  async function add() {
    const name = newName.trim()
    if (!name || busy) return
    setError(null)
    setMessage(null)
    setBusy("new")
    let branch: HallBranchSummary
    try {
      branch = await client.addBranch(name)
    } catch (e) {
      setError(toErrorMessage(e))
      setBusy(null)
      return
    }
    setBusy(null)
    setNewName("")
    setBranches((list) => [...(list ?? []), branch])
    await make(branch)
  }
  return (
    <div className="space-y-2">
      <h3 className="text-sm font-medium">{t("connectTitle")}</h3>
      <p className="text-sm text-muted-foreground">{t("connectHint")}</p>
      {!save && (
        <p className="text-sm text-muted-foreground">{t("desktopOnly")}</p>
      )}
      {branches?.length === 0 && (
        <p className="text-sm text-muted-foreground">{t("noBranches")}</p>
      )}
      {save && (
        <form
          className="flex items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault()
            void add()
          }}
        >
          <Input
            aria-label={t("newBranchName")}
            placeholder={t("newBranchName")}
            value={newName}
            onChange={(e) => setNewName(e.target.value)}
            maxLength={120}
          />
          <Button
            type="submit"
            size="sm"
            disabled={!newName.trim() || busy !== null}
          >
            {t("newBranch")}
          </Button>
        </form>
      )}
      <ul className="space-y-1 text-sm">
        {branches?.map((b) => (
          <li
            key={b.id}
            className="flex items-center justify-between gap-2 rounded-md border px-3 py-2"
          >
            <span>{b.name}</span>
            <Button
              size="sm"
              variant="outline"
              disabled={!save || !b.enabled || busy !== null}
              onClick={() => void make(b)}
            >
              {t("makeFile")}
            </Button>
          </li>
        ))}
      </ul>
      {message && <p role="status">{message}</p>}
      {error && (
        <p role="alert" className="text-sm text-destructive">
          {error}
        </p>
      )}
    </div>
  )
}
