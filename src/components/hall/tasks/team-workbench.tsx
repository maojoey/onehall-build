"use client"
import { useState } from "react"
import { useTranslations } from "next-intl"
import { HallMark } from "@/components/hall/hall-mark"
import { useRemoteConnection } from "@/contexts/remote-connection-context"
import { Button } from "@/components/ui/button"
import { LocalBranchInbox } from "../branches/local-inbox"
import { IntakeRules } from "../branches/intake-rules"
import { PeerDispatch } from "../branches/peer-dispatch"
import { TeamTasks } from "./team-tasks"
import { TeamMailbox } from "../mailbox/team-mailbox"
export function TeamWorkbenchTitle() {
  const t = useTranslations("Hall.workflow")
  return (
    <span className="inline-flex items-center gap-1 text-sm font-medium">
      {t("nav")}
      <HallMark />
    </span>
  )
}
export function TeamWorkbench() {
  const remote = useRemoteConnection()?.connection
  return <TeamWorkbenchBody key={remote?.id ?? "local"} />
}
type View = "peerDispatch" | "intakeRules" | "tasks" | "mailbox" | "branchInbox"
/** The everyday screens; the older team flow sits behind Advanced. */
const MAIN: View[] = ["peerDispatch", "intakeRules"]
const ADVANCED: View[] = ["tasks", "mailbox", "branchInbox"]
function TeamWorkbenchBody() {
  const t = useTranslations("Hall.workflow")
  const inboxT = useTranslations("Hall.branchInbox")
  const [view, setView] = useState<View>("peerDispatch")
  const [advanced, setAdvanced] = useState(false)
  // Opened screens stay mounted so unsaved edits survive switching away.
  const [opened, setOpened] = useState<Set<View>>(() => new Set())
  const [refreshTasksHint, setRefreshTasksHint] = useState(false)
  function open(next: View) {
    setOpened((current) =>
      current.has(next) ? current : new Set(current).add(next)
    )
    setView(next)
  }
  const tab = (value: View) => (
    <Button
      key={value}
      size="sm"
      variant={view === value ? "secondary" : "ghost"}
      aria-pressed={view === value}
      onClick={() => open(value)}
    >
      {t(value)}
    </Button>
  )
  const showAdvanced = advanced || ADVANCED.includes(view)
  return (
    <div className="flex h-full min-h-0 flex-col">
      <nav
        aria-label={t("nav")}
        className="flex flex-wrap items-center gap-2 border-b px-4 py-2"
      >
        {MAIN.map(tab)}
        <Button
          size="sm"
          variant="ghost"
          aria-expanded={showAdvanced}
          className="ml-auto text-muted-foreground"
          disabled={ADVANCED.includes(view)}
          onClick={() => setAdvanced((on) => !on)}
        >
          {t("advanced")}
        </Button>
        {showAdvanced && ADVANCED.map(tab)}
      </nav>
      <div className="min-h-0 flex-1">
        {view === "peerDispatch" && <PeerDispatch />}
        {view === "intakeRules" && <IntakeRules />}
        {opened.has("tasks") && (
          <div hidden={view !== "tasks"} className="h-full">
            {refreshTasksHint && (
              <p
                role="status"
                className="px-4 pt-3 text-sm text-muted-foreground"
              >
                {inboxT("refreshTasksHint")}
              </p>
            )}
            <TeamTasks onOpenMailbox={() => open("mailbox")} />
          </div>
        )}
        {view === "branchInbox" && (
          <LocalBranchInbox
            onAccepted={() => {
              setRefreshTasksHint(true)
              open("tasks")
            }}
          />
        )}
        {opened.has("mailbox") && (
          <div hidden={view !== "mailbox"} className="h-full">
            <TeamMailbox />
          </div>
        )}
      </div>
    </div>
  )
}
