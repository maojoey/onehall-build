import { useCallback, useEffect, useState, type ReactNode } from "react"
import { RefreshCw } from "lucide-react"
import { ApiError } from "./api"

// Load something when the page opens or the hall changes; keep the error.
export function useLoad<T>(fn: () => Promise<T>, deps: unknown[]) {
  const [data, setData] = useState<T | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [tick, setTick] = useState(0)
  useEffect(() => {
    let live = true
    fn().then(
      (d) => {
        if (live) {
          setData(d)
          setError(null)
        }
      },
      (e) => live && setError(message(e))
    )
    return () => {
      live = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [...deps, tick])
  const reload = useCallback(() => setTick((t) => t + 1), [])
  return { data, error, reload }
}

/// While `active`, calls `reload` every `ms` (and right away on change), so a
/// status that changed on the server shows up without a manual refresh.
export function usePollWhile(active: boolean, reload: () => void, ms = 2000) {
  useEffect(() => {
    if (!active) return
    const t = setInterval(() => {
      if (document.visibilityState !== "hidden") reload()
    }, ms)
    return () => clearInterval(t)
  }, [active, reload, ms])
}

export function message(e: unknown): string {
  return e instanceof ApiError || e instanceof Error ? e.message : String(e)
}

export function Err({ text }: { text: string | null }) {
  return text ? <p className="err">{text}</p> : null
}

export function Page({
  title,
  desc,
  children,
}: {
  title: string
  desc?: string
  children: ReactNode
}) {
  return (
    <>
      <div className="page-head">
        <h1>{title}</h1>
        {desc && <p>{desc}</p>}
      </div>
      <div className="stack">{children}</div>
    </>
  )
}

// A titled card. `flush` lets a table run edge to edge.
export function Card({
  title,
  desc,
  actions,
  flush,
  children,
}: {
  title?: string
  desc?: string
  actions?: ReactNode
  flush?: boolean
  children: ReactNode
}) {
  return (
    <section className="card">
      {(title || actions) && (
        <div className="card-head">
          <div className="grow">
            {title && <h2>{title}</h2>}
            {desc && <p>{desc}</p>}
          </div>
          {actions}
        </div>
      )}
      <div className={flush ? "card-body flush" : "card-body"}>{children}</div>
    </section>
  )
}

export function Field({
  label,
  hint,
  full,
  children,
}: {
  label: string
  hint?: string
  full?: boolean
  children: ReactNode
}) {
  return (
    <div className={full ? "field full" : "field"}>
      <span className="label">{label}</span>
      {children}
      {hint && <span className="hint">{hint}</span>}
    </div>
  )
}

export function Empty({ text }: { text: string }) {
  return <p className="empty">{text}</p>
}

export function Table({ head, children }: { head: string[]; children: ReactNode }) {
  return (
    <div className="tablewrap">
      <table>
        <thead>
          <tr>
            {head.map((h, i) => (
              <th key={i}>{h}</th>
            ))}
          </tr>
        </thead>
        <tbody>{children}</tbody>
      </table>
    </div>
  )
}

export function Refresh({ onClick }: { onClick: () => void }) {
  return (
    <button className="sm" onClick={onClick}>
      <RefreshCw size={14} />
      刷新
    </button>
  )
}

// ---- Chinese wording for the values the API returns ----

type Tone = "ok" | "info" | "warn" | "bad" | "neutral"

const STATUS: Record<string, [string, Tone]> = {
  // tasks, attempts
  draft: ["草稿", "neutral"],
  queued: ["排队中", "neutral"],
  starting: ["启动中", "info"],
  running: ["运行中", "info"],
  awaiting_permission: ["等待主人", "warn"],
  cancel_requested: ["正在取消", "warn"],
  cancelled: ["已取消", "neutral"],
  succeeded: ["成功", "ok"],
  failed: ["失败", "bad"],
  interrupted: ["中断", "warn"],
  // cross-hall queue and outbox
  paused: ["已暂停", "warn"],
  done: ["成功", "ok"],
  stopped_by_sender: ["已停止", "neutral"],
  timed_out: ["超时", "bad"],
  steered: ["已并入", "ok"],
  sending: ["发送中", "info"],
  denied: ["被拒绝", "bad"],
  // branch dispatch and pull
  pending_delivery: ["待送达", "neutral"],
  awaiting_acceptance: ["等对方接受", "warn"],
  awaiting_confirmation: ["等待确认", "warn"],
  accepted: ["已接受", "ok"],
  rejected: ["已拒绝", "bad"],
  outcome_unknown: ["结果不明", "warn"],
  claimed: ["已领取", "info"],
  expired: ["已过期", "neutral"],
  uncertain: ["结果不明", "warn"],
  // branches
  online: ["在线", "ok"],
  offline: ["离线", "neutral"],
}

export function statusLabel(s: string): string {
  return STATUS[s]?.[0] ?? s
}

export function Badge({ tone = "neutral", children }: { tone?: Tone; children: ReactNode }) {
  return <span className={`badge ${tone === "neutral" ? "" : tone}`}>{children}</span>
}

export function StatusBadge({ status }: { status: string }) {
  const [label, tone] = STATUS[status] ?? [status, "neutral" as Tone]
  return <Badge tone={tone}>{label}</Badge>
}

const ROLES: Record<string, string> = { head: "堂主", worker: "成员", member: "成员", pm: "项目经理" }
export const roleLabel = (r: string) => ROLES[r] ?? r

const ENGINES: Record<string, string> = { claude_code: "Claude Code", codex: "Codex" }
export const engineLabel = (e: string) => ENGINES[e] ?? e

const TIERS: Record<string, string> = { all: "全部", workspace: "工作区", read_only: "只读" }
export const tierLabel = (t: string) => TIERS[t] ?? t

export const MODES: Record<string, string> = { queue: "排队", steer: "并入当前一轮" }

const DIRECTIONS: Record<string, string> = { in: "收到", out: "派出", local: "本堂", admin: "管理" }
export const directionLabel = (d: string) => DIRECTIONS[d] ?? d

const EVENTS: Record<string, string> = {
  dispatch: "派活",
  cancel: "取消",
  item_edited: "改内容",
  item_moved: "调顺序",
  item_stopped: "停止",
  recovered: "重启恢复",
  queue_paused: "暂停队列",
  queue_resumed: "恢复队列",
  item_paused: "暂停一项",
  item_resumed: "继续一项",
  peer_registered: "登记分堂",
  peer_renamed: "分堂改名",
  peer_enabled: "启用分堂",
  peer_disabled: "停用分堂",
  peer_connected: "分堂连上",
  identity_set: "设置本堂身份",
  identity_conflict: "身份冲突",
  link_saved: "保存总堂地址",
  grant_added: "新增授权",
  grant_revoked: "收回授权",
}
export const eventLabel = (e: string) => EVENTS[e] ?? e

const DECISIONS: Record<string, [string, Tone]> = {
  ok: ["通过", "ok"],
  sent: ["已发出", "ok"],
  accepted: ["已接受", "ok"],
  duplicate: ["重复", "neutral"],
  interrupted: ["中断", "warn"],
  denied_invalid: ["内容无效", "bad"],
  denied_hop_limit: ["转手次数超限", "bad"],
  denied_no_grant: ["没有授权", "bad"],
  denied_rate_limit: ["太频繁", "bad"],
  denied_unknown_target: ["找不到对象", "bad"],
}
export function DecisionBadge({ decision, reason }: { decision: string; reason?: string }) {
  const [label, tone] = DECISIONS[decision] ?? [decision, decision.startsWith("denied") ? "bad" : "neutral"]
  return (
    <span title={reason || undefined}>
      <Badge tone={tone as Tone}>{label}</Badge>
    </span>
  )
}

// ---- times ----

const FULL = new Intl.DateTimeFormat("zh-CN", {
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
})

export function formatTime(iso: string, now = Date.now()): { text: string; full: string } {
  const t = new Date(iso).getTime()
  if (!iso || Number.isNaN(t)) return { text: iso || "—", full: iso }
  const full = FULL.format(t)
  const s = Math.round((now - t) / 1000)
  if (s < 0 || s >= 7 * 86400) return { text: full, full }
  if (s < 60) return { text: "刚刚", full }
  if (s < 3600) return { text: `${Math.floor(s / 60)} 分钟前`, full }
  if (s < 86400) return { text: `${Math.floor(s / 3600)} 小时前`, full }
  return { text: `${Math.floor(s / 86400)} 天前`, full }
}

export function Time({ at }: { at: string }) {
  const { text, full } = formatTime(at)
  return (
    <time dateTime={at} title={full} className="nowrap">
      {text}
    </time>
  )
}

// A button that runs an async action, shows its failure, and then refreshes.
export function Act({
  label,
  run,
  done,
  disabled,
  primary,
  danger,
  small,
}: {
  label: string
  run: () => Promise<unknown>
  done?: () => void
  disabled?: boolean
  primary?: boolean
  danger?: boolean
  small?: boolean
}) {
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const cls = [primary && "primary", danger && "danger", small && "sm"].filter(Boolean).join(" ")
  return (
    <>
      <button
        className={cls || undefined}
        disabled={busy || disabled}
        onClick={async () => {
          setBusy(true)
          setErr(null)
          try {
            await run()
            done?.()
          } catch (e) {
            setErr(message(e))
          } finally {
            setBusy(false)
          }
        }}
      >
        {busy ? "处理中…" : label}
      </button>
      {err && <span className="err"> {err}</span>}
    </>
  )
}

export function short(s: string | null | undefined, n = 80): string {
  const t = (s ?? "").replace(/\s+/g, " ")
  return t.length > n ? t.slice(0, n) + "…" : t
}
