"use client"
import { useCallback, useEffect, useId, useRef, useState } from "react"
import { useTranslations } from "next-intl"
import {
  INTAKE_TIERS,
  isWorkspaceName,
  localIntakeClient,
  suggestWorkspaceName,
  type IntakeOverview,
  type IntakeRule,
  type IntakeSender,
  type IntakeTier,
  type LocalIntakeClient,
  type PullSource,
} from "@/lib/hall/intake-rules"
import type { HallMember } from "@/lib/hall/members"
import { toErrorMessage } from "@/lib/app-error"
import { Button } from "@/components/ui/button"
import { Label } from "@/components/ui/label"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"

export function IntakeRules({
  client: provided,
}: {
  client?: LocalIntakeClient | null
}) {
  const t = useTranslations("Hall.intakeRules")
  const [client] = useState(() =>
    provided === undefined ? localIntakeClient() : provided
  )
  if (!client)
    return <p className="p-4 text-sm text-muted-foreground">{t("localOnly")}</p>
  return <RulesBody client={client} />
}

function RulesBody({ client }: { client: LocalIntakeClient }) {
  const t = useTranslations("Hall.intakeRules")
  const [overview, setOverview] = useState<IntakeOverview | null>(null)
  const [members, setMembers] = useState<HallMember[]>([])
  const [error, setError] = useState<string | null>(null)
  const [loading, setLoading] = useState(false)
  const epoch = useRef(0)
  const load = useCallback(async () => {
    const generation = ++epoch.current
    setLoading(true)
    setError(null)
    try {
      const [next, people] = await Promise.all([
        client.overview(),
        client.members(),
      ])
      if (generation === epoch.current) {
        setOverview(next)
        setMembers(people)
      }
    } catch (e) {
      if (generation === epoch.current) setError(toErrorMessage(e))
    } finally {
      if (generation === epoch.current) setLoading(false)
    }
  }, [client])
  useEffect(() => {
    const generation = epoch
    void load()
    return () => {
      generation.current++
    }
  }, [load])
  const senders = overview?.senders.filter((s) => s.enabled) ?? []
  return (
    <section className="h-full space-y-4 overflow-auto p-4">
      <p className="text-sm text-muted-foreground">{t("hint")}</p>
      <Button variant="outline" disabled={loading} onClick={() => void load()}>
        {t("refresh")}
      </Button>
      {error && <p role="alert">{error}</p>}
      {overview && senders.length === 0 && <p>{t("noSenders")}</p>}
      {overview &&
        senders.map((sender) => {
          const rule = overview.grants.find(
            (g) => g.issuerId === sender.issuerId
          )
          return (
            <RuleCard
              key={`${sender.issuerId}:${rule?.revision ?? 0}`}
              sender={sender}
              rule={rule}
              members={members}
              client={client}
              onSaved={() => void load()}
            />
          )
        })}
      {overview && (
        <ConnectHeadquarters
          client={client}
          senders={senders}
          onConnected={() => void load()}
        />
      )}
      {overview && overview.runs.length > 0 && (
        <div className="space-y-2">
          <h3 className="text-sm font-medium">{t("recent")}</h3>
          <ul className="space-y-1 text-sm">
            {overview.runs.map((run) => (
              <li key={run.dispatchId} className="rounded-md border px-3 py-2">
                <span className="font-medium">{run.title}</span>
                {" · "}
                {t(`state.${run.state}`)}
                {run.reason && (
                  <span className="text-muted-foreground">
                    {" · "}
                    {run.reason}
                  </span>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  )
}

function RuleCard({
  sender,
  rule,
  members,
  client,
  onSaved,
}: {
  sender: IntakeSender
  rule: IntakeRule | undefined
  members: HallMember[]
  client: LocalIntakeClient
  onSaved: () => void
}) {
  const t = useTranslations("Hall.intakeRules")
  const id = useId()
  // New rules: read-only, and headquarters may start work without a click.
  const [tier, setTier] = useState<IntakeTier>(rule?.tier ?? "read_only")
  const [autoStart, setAutoStart] = useState(rule?.autoStart ?? true)
  const [enabled, setEnabled] = useState(rule?.enabled ?? true)
  const [maxRunning, setMaxRunning] = useState(rule?.maxRunning ?? 2)
  const [readOwner, setReadOwner] = useState(rule?.readOwnerSessions ?? false)
  const [rules, setRules] = useState(rule?.rules ?? "")
  const [names, setNames] = useState<Record<string, string>>(() =>
    Object.fromEntries(
      (rule?.workspaces ?? []).map((w) => [w.memberId, w.name])
    )
  )
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const chosen = Object.entries(names)
  const invalid = chosen.some(([, name]) => !isWorkspaceName(name))
  function toggle(member: HallMember, on: boolean) {
    setSaved(false)
    setNames((current) => {
      const next = { ...current }
      if (on)
        next[member.memberId] = suggestWorkspaceName(
          member.name,
          member.memberId
        )
      else delete next[member.memberId]
      return next
    })
  }
  async function save() {
    if (busy || invalid) return
    setBusy(true)
    setError(null)
    setSaved(false)
    try {
      await client.save({
        issuerId: sender.issuerId,
        expectedRevision: rule?.revision ?? 0,
        tier,
        autoStart,
        rules,
        maxRunning,
        enabled,
        readOwnerSessions: readOwner,
        workspaces: chosen.map(([memberId, name]) => ({ memberId, name })),
      })
      setSaved(true)
      onSaved()
    } catch (e) {
      setError(toErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  return (
    <article className="space-y-3 rounded-md border p-3">
      <p className="font-medium">{t("sender", { name: sender.name })}</p>
      {!rule && <p className="text-sm text-muted-foreground">{t("noRule")}</p>}
      <fieldset className="space-y-1">
        <legend className="text-sm font-medium">{t("workspaces")}</legend>
        {members.length === 0 && (
          <p className="text-sm text-muted-foreground">{t("noMembers")}</p>
        )}
        {members.map((m) => {
          const on = m.memberId in names
          return (
            <div key={m.memberId} className="flex items-center gap-2">
              <input
                id={`${id}-${m.memberId}`}
                type="checkbox"
                checked={on}
                disabled={busy}
                onChange={(e) => toggle(m, e.target.checked)}
              />
              <Label htmlFor={`${id}-${m.memberId}`} className="min-w-24">
                {m.name}
                {!m.enabled && ` (${t("memberOff")})`}
              </Label>
              {on && (
                <Input
                  aria-label={t("workspaceName", { name: m.name })}
                  className="h-8 max-w-56"
                  value={names[m.memberId]}
                  disabled={busy}
                  onChange={(e) => {
                    setSaved(false)
                    setNames((c) => ({ ...c, [m.memberId]: e.target.value }))
                  }}
                />
              )}
            </div>
          )
        })}
        {invalid && <p className="text-sm text-destructive">{t("nameRule")}</p>}
      </fieldset>
      <fieldset className="space-y-1">
        <legend className="text-sm font-medium">{t("tier")}</legend>
        {INTAKE_TIERS.map((value) => (
          <div key={value} className="flex items-start gap-2">
            <input
              id={`${id}-tier-${value}`}
              type="radio"
              name={`${id}-tier`}
              checked={tier === value}
              disabled={busy}
              onChange={() => {
                setSaved(false)
                setTier(value)
              }}
            />
            <Label htmlFor={`${id}-tier-${value}`} className="block">
              <span className="font-medium">{t(`tiers.${value}.name`)}</span>
              <span className="block text-sm text-muted-foreground">
                {t(`tiers.${value}.detail`)}
              </span>
            </Label>
          </div>
        ))}
        {tier === "all" && (
          <p role="note" className="text-sm text-destructive">
            {t("allWarning")}
          </p>
        )}
      </fieldset>
      <div className="flex items-center gap-2">
        <input
          id={`${id}-auto`}
          type="checkbox"
          checked={autoStart}
          disabled={busy}
          onChange={(e) => {
            setSaved(false)
            setAutoStart(e.target.checked)
          }}
        />
        <Label htmlFor={`${id}-auto`}>{t("autoStart")}</Label>
      </div>
      <div className="flex items-center gap-2">
        <input
          id={`${id}-enabled`}
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(e) => {
            setSaved(false)
            setEnabled(e.target.checked)
          }}
        />
        <Label htmlFor={`${id}-enabled`}>{t("enabled")}</Label>
      </div>
      <div className="flex items-start gap-2">
        <input
          id={`${id}-owner`}
          type="checkbox"
          checked={readOwner}
          disabled={busy}
          onChange={(e) => {
            setSaved(false)
            setReadOwner(e.target.checked)
          }}
        />
        <Label htmlFor={`${id}-owner`} className="block">
          <span className="font-medium">{t("readOwner")}</span>
          <span className="block text-sm text-muted-foreground">
            {t("readOwnerDetail")}
          </span>
        </Label>
      </div>
      <div className="space-y-1">
        <Label htmlFor={`${id}-max`}>{t("maxRunning")}</Label>
        <Input
          id={`${id}-max`}
          type="number"
          min={1}
          max={8}
          className="h-8 max-w-24"
          value={maxRunning}
          disabled={busy}
          onChange={(e) => {
            setSaved(false)
            setMaxRunning(Math.min(8, Math.max(1, Number(e.target.value) || 1)))
          }}
        />
      </div>
      <div className="space-y-1">
        <Label htmlFor={`${id}-rules`}>{t("rules")}</Label>
        <Textarea
          id={`${id}-rules`}
          value={rules}
          disabled={busy}
          placeholder={t("rulesPlaceholder")}
          onChange={(e) => {
            setSaved(false)
            setRules(e.target.value)
          }}
        />
      </div>
      {error && (
        <p role="alert" className="text-sm text-destructive">
          {error}
        </p>
      )}
      {saved && <p role="status">{t("saved")}</p>}
      <Button disabled={busy || invalid} onClick={() => void save()}>
        {t("save")}
      </Button>
    </article>
  )
}

const NEW_SENDER = "new"

/** The branch's half of connecting: open the file headquarters made. */
function ConnectHeadquarters({
  client,
  senders,
  onConnected,
}: {
  client: LocalIntakeClient
  senders: IntakeSender[]
  onConnected: () => void
}) {
  const t = useTranslations("Hall.intakeRules")
  const id = useId()
  const [sources, setSources] = useState<PullSource[]>([])
  const [sender, setSender] = useState(senders[0]?.issuerId ?? NEW_SENDER)
  const [name, setName] = useState("")
  const [address, setAddress] = useState("")
  const [plainHttp, setPlainHttp] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [done, setDone] = useState(false)
  const refresh = useCallback(async () => {
    try {
      setSources(await client.sources())
    } catch {
      setSources([])
    }
  }, [client])
  useEffect(() => {
    void refresh()
  }, [refresh])
  const isHttp = address.trim().startsWith("http://")
  const ready =
    /^https?:\/\/\S+$/.test(address.trim()) &&
    (sender !== NEW_SENDER || name.trim().length > 0) &&
    (!isHttp || plainHttp)
  async function connect() {
    if (busy || !ready) return
    setError(null)
    setDone(false)
    const { open } = await import("@tauri-apps/plugin-dialog")
    const path = await open({ multiple: false })
    if (typeof path !== "string") return
    setBusy(true)
    try {
      const issuerId =
        sender === NEW_SENDER
          ? (await client.trustHeadquarters(name.trim())).issuerId
          : sender
      await client.connect({
        issuerId,
        baseUrl: address.trim(),
        path,
        acknowledgeTrustedTransport: isHttp && plainHttp,
      })
      setDone(true)
      await refresh()
      onConnected()
    } catch (e) {
      setError(toErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }
  const nameOf = (issuer: string) =>
    senders.find((s) => s.issuerId === issuer)?.name ?? issuer.slice(0, 8)
  return (
    <section className="space-y-2 rounded-md border p-3">
      <h3 className="text-sm font-medium">{t("connectTitle")}</h3>
      <p className="text-sm text-muted-foreground">{t("connectHint")}</p>
      {sources.length > 0 && (
        <ul className="space-y-1 text-sm">
          {sources.map((s) => (
            <li key={s.issuerId}>
              {t("connectedTo", { name: nameOf(s.issuerId), url: s.baseUrl })}
            </li>
          ))}
        </ul>
      )}
      <div className="space-y-1">
        <Label htmlFor={`${id}-sender`}>{t("connectSender")}</Label>
        <select
          id={`${id}-sender`}
          className="h-8 max-w-72 rounded-md border bg-background px-2 text-sm"
          value={sender}
          disabled={busy}
          onChange={(e) => setSender(e.target.value)}
        >
          {senders.map((s) => (
            <option key={s.issuerId} value={s.issuerId}>
              {s.name}
            </option>
          ))}
          <option value={NEW_SENDER}>{t("connectNewSender")}</option>
        </select>
      </div>
      {sender === NEW_SENDER && (
        <div className="space-y-1">
          <Label htmlFor={`${id}-name`}>{t("connectName")}</Label>
          <Input
            id={`${id}-name`}
            className="h-8 max-w-72"
            value={name}
            maxLength={80}
            disabled={busy}
            onChange={(e) => setName(e.target.value)}
          />
        </div>
      )}
      <div className="space-y-1">
        <Label htmlFor={`${id}-url`}>{t("connectAddress")}</Label>
        <Input
          id={`${id}-url`}
          className="h-8 max-w-96"
          placeholder="https://"
          value={address}
          disabled={busy}
          onChange={(e) => setAddress(e.target.value)}
        />
      </div>
      {isHttp && (
        <div className="flex items-start gap-2">
          <input
            id={`${id}-http`}
            type="checkbox"
            checked={plainHttp}
            disabled={busy}
            onChange={(e) => setPlainHttp(e.target.checked)}
          />
          <Label htmlFor={`${id}-http`} className="text-destructive">
            {t("connectPlainHttp")}
          </Label>
        </div>
      )}
      <Button disabled={busy || !ready} onClick={() => void connect()}>
        {t("connectChoose")}
      </Button>
      {done && <p role="status">{t("connectDone")}</p>}
      {error && (
        <p role="alert" className="text-sm text-destructive">
          {error}
        </p>
      )}
    </section>
  )
}
