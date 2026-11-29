import { useCallback, useEffect, useState } from "react"
import {
  ExternalLink, FolderOpen, Inbox, KeyRound, ListChecks, LogOut, Menu, Network, ScrollText, Send, Users,
} from "lucide-react"
import * as api from "./api"
import { Branches } from "./branches"
import { AuditLog, Dispatch, Grants, Queue } from "./cross"
import { Exchange } from "./exchange"
import { Members } from "./members"
import { Tasks } from "./tasks"
import { Err, Field, message } from "./ui"

const PAGES = [
  ["members", "成员", Users],
  ["tasks", "任务", ListChecks],
  ["queue", "收到的活", Inbox],
  ["dispatch", "派活", Send],
  ["grants", "授权", KeyRound],
  ["branches", "分堂", Network],
  ["audit", "审计", ScrollText],
  ["exchange", "文件", FolderOpen],
] as const
type Page = (typeof PAGES)[number][0]

export function Login({ done }: { done: () => void }) {
  const [pw, setPw] = useState("")
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  return (
    <div className="login-wrap">
      <form
        className="card login"
        onSubmit={async (e) => {
          e.preventDefault()
          setBusy(true)
          try {
            await api.login(pw)
            done()
          } catch (x) {
            setErr(message(x))
          } finally {
            setBusy(false)
          }
        }}
      >
        <div className="brand">
          <span className="logo">堂</span>一堂
        </div>
        <p className="sub">输入口令进入控制台。</p>
        <Field label="口令">
          <input
            type="password"
            placeholder="口令"
            autoFocus
            value={pw}
            onChange={(e) => setPw(e.target.value)}
          />
        </Field>
        <Err text={err} />
        <button type="submit" className="primary" disabled={busy || !pw}>
          登录
        </button>
      </form>
    </div>
  )
}

export function App() {
  const [state, setState] = useState<"loading" | "out" | "in">("loading")
  const check = useCallback(
    () =>
      api.me().then(
        () => setState("in"),
        () => setState("out")
      ),
    []
  )
  useEffect(() => {
    check()
  }, [check])
  if (state === "loading") return <p className="sub pad">加载中…</p>
  if (state === "out") return <Login done={check} />
  return <Shell out={() => setState("out")} />
}

function Shell({ out }: { out: () => void }) {
  const [list, setList] = useState<api.Branches | null>(null)
  const [hall, setHall] = useState<string | null>(null)
  const [page, setPage] = useState<Page>("members")
  const [err, setErr] = useState<string | null>(null)
  const [menu, setMenu] = useState(false)
  const refresh = useCallback(
    () => api.branches().then(setList, (e) => setErr(message(e))),
    []
  )
  useEffect(() => {
    refresh()
    const t = setInterval(refresh, 10_000)
    return () => clearInterval(t)
  }, [refresh])

  const View = {
    members: Members,
    tasks: Tasks,
    queue: Queue,
    dispatch: Dispatch,
    grants: Grants,
    branches: Branches,
    audit: AuditLog,
    exchange: Exchange,
  }[page]

  const online = (list?.branches ?? []).filter((b) => b.enabled)
  const curName = hall ?? list?.self?.name ?? "本堂"
  const pick = (name: string | null) => {
    setHall(name)
    setMenu(false)
  }

  return (
    <div className="shell">
      <div className="topbar">
        <button className="ghost" aria-label="菜单" onClick={() => setMenu(true)}>
          <Menu size={20} />
        </button>
        <div className="brand">
          <span className="logo">堂</span>
          一堂
          <span className="cur">{curName}</span>
        </div>
      </div>
      <div className={menu ? "scrim open" : "scrim"} onClick={() => setMenu(false)} />
      <aside className={menu ? "sidebar open" : "sidebar"}>
        <div className="brand">
          <span className="logo">堂</span>一堂
        </div>
        <div role="group" aria-label="切换堂">
          <div className="side-label">堂</div>
          <div className="halls">
            <button className={hall === null ? "hall on" : "hall"} onClick={() => pick(null)}>
              <span className="dot on" />
              <span className="grow">
                {list?.self?.name ?? "本堂"} <small>本堂</small>
              </span>
            </button>
            {online.map((b) => (
              <button
                key={b.hallId}
                className={hall === b.name ? "hall on" : "hall"}
                disabled={!b.online}
                onClick={() => pick(b.name)}
              >
                <span className={b.online ? "dot on" : "dot"} />
                <span className="grow">{b.name}</span>
                {!b.online && <small>离线</small>}
              </button>
            ))}
          </div>
        </div>
        {(hall || list?.localCodeg) && (
          <button
            className="sm"
            onClick={async () => {
              try {
                const r = await api.openCodeg(hall ?? api.LOCAL_CODEG)
                window.location.assign(r.url)
              } catch (e) {
                setErr(message(e))
              }
            }}
          >
            <ExternalLink size={14} />
            打开 Codeg
          </button>
        )}
        <nav className="nav">
          {PAGES.map(([k, label, Icon]) => (
            <button
              key={k}
              className={k === page ? "on" : ""}
              aria-current={k === page ? "page" : undefined}
              onClick={() => {
                setPage(k)
                setMenu(false)
              }}
            >
              <Icon size={17} />
              {label}
            </button>
          ))}
        </nav>
        <div className="side-foot">
          <button
            className="ghost"
            onClick={async () => {
              await api.logout().catch(() => undefined)
              out()
            }}
          >
            <LogOut size={16} />
            退出
          </button>
        </div>
      </aside>
      <main className="content">
        <Err text={err} />
        {/* A new key per hall so nothing from the other hall lingers. */}
        <View key={hall ?? ""} hall={hall} />
      </main>
    </div>
  )
}
