import { useEffect, useState } from "react"
import { ChevronRight, Download } from "lucide-react"
import { call, downloadUrl, type Hall } from "./api"
import { Progress, sizeLabel } from "./attach"
import { Badge, Card, Empty, Err, message, Page, Refresh, Table, Time, useLoad } from "./ui"

type Transfer = {
  xferId: string
  peer: string
  direction: "send" | "recv"
  kind: string
  name: string
  size: number
  status: string
  reason: string
  offset: number
  updatedAt: string
}

const XFER_STATUS: Record<string, [string, "ok" | "info" | "warn" | "bad" | "neutral"]> = {
  pending: ["等待开始", "neutral"],
  active: ["传输中", "info"],
  complete: ["已完成", "ok"],
  failed: ["失败", "bad"],
  cancelled: ["已取消", "neutral"],
}
const open = (s: string) => s === "pending" || s === "active"

// File exchange is driven by tagged actions; the advanced box sends one and
// shows the answer as it is. Files themselves move over the byte routes.
export function Exchange({ hall }: { hall: Hall }) {
  const list = useLoad(() => call<Transfer[]>(hall, "cross", "transfers", { limit: 200 }), [hall])
  const anyOpen = (list.data ?? []).some((t) => open(t.status))
  const { reload } = list
  // While something is moving the list follows it.
  useEffect(() => {
    if (!anyOpen) return
    const t = setInterval(reload, 1500)
    return () => clearInterval(t)
  }, [anyOpen, reload])
  const [text, setText] = useState('{"action": "artifacts"}')
  const [out, setOut] = useState("")
  const [err, setErr] = useState<string | null>(null)
  return (
    <Page title="文件" desc="堂与堂之间正在传和传过的文件。">
      <Card flush actions={<Refresh onClick={reload} />}>
        <Err text={list.error} />
        {list.data?.length === 0 ? (
          <Empty text="还没有文件往来。派活或交回结果时带上文件，这里就会出现。" />
        ) : (
          list.data && (
            <Table head={["方向", "文件", "对方", "进度", "状态", "更新", ""]}>
              {list.data.map((t) => {
                const [label, tone] = XFER_STATUS[t.status] ?? [t.status, "neutral" as const]
                return (
                  <tr key={`${t.xferId}-${t.direction}-${t.peer}`}>
                    <td>
                      <Badge tone={t.direction === "recv" ? "info" : "neutral"}>
                        {t.direction === "recv" ? "收" : "发"}
                        {t.kind === "result" ? "·结果" : "·附件"}
                      </Badge>
                    </td>
                    <td className="wrap">{t.name}</td>
                    <td className="nowrap">{t.peer}</td>
                    <td style={{ minWidth: 150 }}>
                      <div className="sub">
                        {sizeLabel(t.offset)} / {sizeLabel(t.size)}
                      </div>
                      <Progress value={t.offset} total={t.size} />
                    </td>
                    <td>
                      <Badge tone={tone}>{label}</Badge>
                      {t.reason && t.status !== "complete" && <div className="sub wrap">{t.reason}</div>}
                    </td>
                    <td>
                      <Time at={t.updatedAt} />
                    </td>
                    <td className="actions">
                      {(t.status === "complete" || (t.direction === "send" && open(t.status))) && (
                        <a className="dl" href={downloadUrl(hall, t.xferId)} download={t.name}>
                          <Download size={13} /> 下载
                        </a>
                      )}
                    </td>
                  </tr>
                )
              })}
            </Table>
          )
        )}
      </Card>
      <section className="card">
        <details className="adv">
          <summary>
            <ChevronRight size={16} style={{ transition: "transform 0.15s" }} />
            高级
          </summary>
          <div className="card-body">
            <p className="sub">直接发一条文件交换的原始请求（JSON），原样显示返回。</p>
            <Err text={err} />
            <textarea
              rows={5}
              spellCheck={false}
              style={{ fontFamily: "ui-monospace, Menlo, monospace", fontSize: 12.5 }}
              value={text}
              onChange={(e) => setText(e.target.value)}
            />
            <div className="form-actions">
              <button
                className="primary"
                onClick={async () => {
                  setErr(null)
                  try {
                    const r = await call(hall, "api", "hall_exchange", { request: JSON.parse(text) })
                    setOut(JSON.stringify(r, null, 2))
                  } catch (e) {
                    setErr(message(e))
                  }
                }}
              >
                发送
              </button>
            </div>
            {out && <pre>{out}</pre>}
          </div>
        </details>
      </section>
    </Page>
  )
}
