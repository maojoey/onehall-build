import { useCallback, useEffect, useState } from "react"
import {
  PackageCheck, LayoutDashboard, ExternalLink, FolderOpen, Inbox, KeyRound, ListChecks, LogOut, Menu, Network, ScrollText, Send, Users,
} from "lucide-react"
import * as api from "./api"
import { Branches } from "./branches"
import { AuditLog, Dispatch, Grants, Queue, Team } from "./cross"
import { Projects } from "./projects"
import { Versions } from "./versions"
import { Overview, TeamMap } from "./team-map"
import { Exchange } from "./exchange"
import { Members } from "./members"
import { Tasks } from "./tasks"
import { Err, Field, message } from "./ui"
import { codegReturn } from "./navigation"

const PAGES = [
  ["overview", "各堂概览", LayoutDashboard],
  ["versions", "版本管理", PackageCheck],
  ["members", "成员", Users],
  ["tasks", "任务", ListChecks],
  ["queue", "收到的活", Inbox],
  ["projects", "项目成员画布", FolderOpen],
  ["team-map", "团队图", Network],
  ["team", "团队", Users],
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
  const [identity, setIdentity] = useState<{ name: string; number: string | null } | null>(null)
  useEffect(() => {
    let current = true
    api.loginInfo(branchIdFromPath()).then((value) => {
      if (current && value?.name) setIdentity(value)
    }).catch(() => undefined)
    return () => { current = false }
  }, [])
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
          <span className="logo">堂</span>{identity ? (
            <span>{identity.number ? `${identity.number} · ${identity.name}` : identity.name}</span>
          ) : "一堂"}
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
        () => {
          const resume = codegReturn(window.location.search, window.location.origin)
          if (resume) window.location.replace(resume)
          else setState("in")
        },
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

function branchIdFromPath() {
  const match = /^\/_hall\/b\/([^/]+)\/?$/.exec(window.location.pathname)
  if (!match) return null
  try {
    return decodeURIComponent(match[1])
  } catch {
    return null
  }
}

function Shell({ out }: { out: () => void }) {
  const [list, setList] = useState<api.Branches | null>(null)
  const [hallId, setHallId] = useState(branchIdFromPath)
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
  useEffect(() => {
    const sync = () => setHallId(branchIdFromPath())
    window.addEventListener("popstate", sync)
    return () => window.removeEventListener("popstate", sync)
  }, [])

  const View = {
    overview: Overview,
    versions: Versions,
    members: Members,
    tasks: Tasks,
    queue: Queue,
    team: Team,
    "team-map": TeamMap,
    projects: Projects,
    dispatch: Dispatch,
    grants: Grants,
    branches: Branches,
    audit: AuditLog,
    exchange: Exchange,
  }[page]

  const online = (list?.branches ?? []).filter((b) => b.enabled)
  const selected = online.find((b) => b.hallId === hallId)
  const hall = selected?.name ?? null
  const curName = hall ?? list?.self?.name ?? "本堂"
  const pick = (id: string | null) => {
    if (id !== hallId) {
      window.history.pushState(null, "", id ? `/_hall/b/${encodeURIComponent(id)}/` : "/_hall/")
      setHallId(id)
    }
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
            <button className={hallId === null ? "hall on" : "hall"} onClick={() => pick(null)}>
              <span className="dot on" />
              <span className="grow">
                {list?.self?.name ?? "本堂"} <small>本堂</small>
              </span>
            </button>
            {online.map((b) => (
              <button
                key={b.hallId}
                className={hallId === b.hallId ? "hall on" : "hall"}
                disabled={!b.online}
                onClick={() => pick(b.hallId)}
              >
                <span className={b.online ? "dot on" : "dot"} />
                <span className="grow">{b.name}</span>
                {!b.online && <small>离线</small>}
              </button>
            ))}
          </div>
        </div>
        {(hallId === null ? list?.localCodeg : selected?.online) && (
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
        {page === "overview" || page === "versions" || hallId === null || selected?.online ? (
          <View key={hall ?? ""} hall={hall} />
        ) : list ? (
          <p className="sub">{selected ? "分堂离线" : "分堂不存在或已停用"}</p>
        ) : (
          <p className="sub">加载中…</p>
        )}
      </main>
    </div>
  )
}
