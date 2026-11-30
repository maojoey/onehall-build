import { useState } from "react"
import { call, openCodeg, LOCAL_CODEG, type CodegLink, type Hall } from "./api"
import { ExternalLink } from "lucide-react"
import { Attach } from "./attach"
import { FileLinks } from "./files"
import { Act, Card, Empty, Err, Field, Page, Refresh, StatusBadge, Table, Time, engineLabel, useLoad, usePollWhile } from "./ui"

type Member = { memberId: string; name: string; engine: string; enabled: boolean }

type Task = {
  taskId: string
  memberId: string
  title: string
  status: string
  revision: number
  updatedAt: string
}

const FINAL = ["succeeded", "failed", "cancelled", "completed"]
// While the agent is working its session file is being written; Codex also
// lets only one client write a session at a time.
const RUNNING = ["running", "awaiting_permission", "cancel_requested"]
const LIVE = [...RUNNING, "queued", "starting"]

export function Tasks({ hall }: { hall: Hall }) {
  const { data, error, reload } = useLoad(
    () => call<Task[]>(hall, "api", "hall_list_tasks", { filter: {} }),
    [hall]
  )
  const [open, setOpen] = useState<string | null>(null)
  // Runs a restart cut off and could not prove gone: the member stays blocked
  // until the owner says they are handled.
  const orphans = useLoad(
    () => call<string[]>(hall, "cross", "orphans", {}).catch(() => [] as string[]),
    [hall, data]
  )
  const stuck = orphans.data ?? []
  // A stop or a finish shows at once, not at the next manual refresh.
  usePollWhile((data ?? []).some((t) => LIVE.includes(t.status)), reload)
  return (
    <Page title="任务" desc="这个堂里的任务，点标题看详情。">
      <NewTask
        hall={hall}
        created={(id) => {
          setOpen(id)
          reload()
        }}
      />
      <Card flush actions={<Refresh onClick={reload} />}>
        <Err text={error} />
        {stuck.length > 0 && (
          <p className="sub" style={{ padding: "8px 12px" }}>
            有 {stuck.length} 个任务在程序重启时被打断，没能确认它的进程已经退出，所以对应成员暂时不能接新活。
            确认没有残留后，点这一行的“处理”放开成员。
          </p>
        )}
        {data?.length === 0 ? (
          <Empty text="还没有任务。" />
        ) : (
          data && (
            <Table head={["标题", "状态", "更新", ""]}>
              {data.map((t) => (
                <tr key={t.taskId}>
                  <td className="wrap">
                    <button className="link" onClick={() => setOpen(t.taskId)}>
                      {t.title}
                    </button>
                  </td>
                  <td>
                    <StatusBadge status={t.status} />
                  </td>
                  <td>
                    <Time at={t.updatedAt} />
                  </td>
                  <td className="actions">
                    {stuck.includes(t.taskId) && (
                      <Act
                        small
                        label="处理"
                        run={async () => {
                          if (!window.confirm("确认这个任务的进程已经退出（或不用管）？处理后成员就能接新活，任务保持“中断”，不会重跑。")) return
                          await call(hall, "cross", "resolve_orphan", { taskId: t.taskId })
                        }}
                        done={() => {
                          reload()
                          orphans.reload()
                        }}
                      />
                    )}
                    {!FINAL.includes(t.status) && !stuck.includes(t.taskId) && (
                      <Act
                        small
                        danger
                        label="取消"
                        run={() =>
                          call(hall, "api", "hall_cancel_task", {
                            taskId: t.taskId,
                            expectedRevision: t.revision,
                          })
                        }
                        done={reload}
                      />
                    )}
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
      {open && <Detail hall={hall} id={open} close={() => setOpen(null)} />}
    </Page>
  )
}

// A task for one of this hall's members, with files if wanted.
function NewTask({ hall, created }: { hall: Hall; created: (taskId: string) => void }) {
  const members = useLoad(() => call<Member[]>(hall, "api", "hall_list_members"), [hall])
  const [f, setF] = useState({ memberId: "", title: "", body: "" })
  const [files, setFiles] = useState<{ ids: string[]; busy: boolean }>({ ids: [], busy: false })
  const [round, setRound] = useState(0)
  const list = (members.data ?? []).filter((m) => m.enabled)
  const memberId = f.memberId || list[0]?.memberId || ""
  return (
    <Card title="新建任务">
      <Err text={members.error} />
      <div className="form">
        <Field label="成员">
          <select aria-label="成员" value={memberId} onChange={(e) => setF({ ...f, memberId: e.target.value })}>
            {list.length === 0 && <option value="">没有可用的成员</option>}
            {list.map((m) => (
              <option key={m.memberId} value={m.memberId}>
                {m.name}
                {m.engine ? ` · ${engineLabel(m.engine)}` : ""}
              </option>
            ))}
          </select>
        </Field>
        <Field label="标题" full>
          <input placeholder="任务标题" value={f.title} onChange={(e) => setF({ ...f, title: e.target.value })} />
        </Field>
        <Field label="内容" full>
          <textarea rows={4} placeholder="要做什么" value={f.body} onChange={(e) => setF({ ...f, body: e.target.value })} />
        </Field>
        <div className="full">
          <Attach hall={hall} reset={round} onChange={(ids, busy) => setFiles({ ids, busy })} />
        </div>
      </div>
      <div className="form-actions">
        <Act
          primary
          label="新建任务"
          disabled={!memberId || !f.title.trim() || files.busy}
          run={async () => {
            const r = await call<{ taskId: string }>(hall, "cross", "task_create", {
              memberId,
              title: f.title,
              body: f.body,
              uploads: files.ids,
            })
            setF({ memberId, title: "", body: "" })
            setRound((n) => n + 1)
            created(r.taskId)
          }}
        />
        {files.busy && <span className="sub">文件还在上传，传完才能新建。</span>}
      </div>
    </Card>
  )
}

type Runtime = {
  attemptId: string
  stage: string
  externalSessionId?: string | null
  agent?: string | null
}

type Detail = {
  title: string
  description: string
  status: string
  runtimes?: Runtime[]
  results: { outcome: string; body: string }[]
  history: { event?: string; at?: string }[]
}

type QueueItem = { taskId: string | null; files: string; resultFiles: string }

function Detail({ hall, id, close }: { hall: Hall; id: string; close: () => void }) {
  const { data, error, reload } = useLoad(
    () => call<Detail>(hall, "api", "hall_get_task", { taskId: id }),
    [hall, id]
  )
  usePollWhile(!!data && LIVE.includes(data.status), reload)
  // Work that came from another hall carries its files; show them to download.
  const items = useLoad(
    () => call<QueueItem[]>(hall, "cross", "queue", { limit: 200 }).catch(() => [] as QueueItem[]),
    [hall, id, data?.status]
  )
  const item = (items.data ?? []).find((i) => i.taskId === id)
  return (
    <Card
      title={data?.title ?? "任务详情"}
      actions={
        <button className="sm" onClick={close}>
          关闭
        </button>
      }
    >
      <Err text={error} />
      {data && (
        <>
          <div className="row">
            <StatusBadge status={data.status} />
          </div>
          {data.description && <pre>{data.description}</pre>}
          {item && <FileLinks hall={hall} json={item.files} label="收到的文件" />}
          {item && <FileLinks hall={hall} json={item.resultFiles} label="交回的文件" />}
          {(data.runtimes ?? []).map(
            (r) =>
              r.externalSessionId &&
              r.agent && (
                <OpenInCodeg
                  key={r.attemptId}
                  hall={hall}
                  agent={r.agent}
                  sessionId={r.externalSessionId}
                  running={RUNNING.includes(data.status)}
                />
              )
          )}
          {(data.results ?? []).map((r, i) => (
            <div key={i} className="stack" style={{ gap: 6 }}>
              <div>
                <StatusBadge status={r.outcome} />
              </div>
              <pre>{r.body}</pre>
            </div>
          ))}
        </>
      )}
    </Card>
  )
}

const WHY: Record<string, string> = {
  not_configured: "这个堂没有配置网页版 Codeg，只能用桌面版链接。",
  unknown_session: "Codeg 看不到这个会话（工作目录或智能体配置目录不同）。",
  unreachable: "连不上 Codeg。",
  unsupported_agent: "这种智能体的会话不在 Codeg 里打开。",
  bad_session_id: "会话 id 不合规，不能做链接。",
}

// Asked on click, not when the page opens: finding the session may make Codeg
// add a row for it.
function OpenInCodeg({
  hall,
  agent,
  sessionId,
  running,
}: {
  hall: Hall
  agent: string
  sessionId: string
  running: boolean
}) {
  const [link, setLink] = useState<CodegLink | null>(null)
  const [error, setError] = useState<string | null>(null)
  return (
    <div className="row">
      <button
        disabled={running}
        title={running ? "运行中不能在 Codeg 里打开：等它结束" : undefined}
        onClick={async () => {
          setError(null)
          try {
            setLink(await call<CodegLink>(hall, "cross", "codeg_session", { agent, sessionId }))
          } catch (e) {
            setError(e instanceof Error ? e.message : String(e))
          }
        }}
      >
        <ExternalLink size={14} />
        在 Codeg 中打开
      </button>
      <Err text={error} />
      {link?.deepLink && (
        <>
          <a href={link.deepLink}>桌面版 Codeg</a>
        </>
      )}
      {link?.webPath && (
        <>
          <a
            href={link.webPath}
            onClick={async (e) => {
              e.preventDefault()
              try {
                const entry = await openCodeg(hall ?? LOCAL_CODEG)
                window.location.assign(new URL(link.webPath!, new URL(entry.url, window.location.href)).href)
              } catch (err) {
                setError(err instanceof Error ? err.message : String(err))
              }
            }}
          >
            网页版 Codeg
          </a>
        </>
      )}
      {link && link.state !== "ready" && <span className="sub">{WHY[link.state] ?? link.reason}</span>}
    </div>
  )
}
