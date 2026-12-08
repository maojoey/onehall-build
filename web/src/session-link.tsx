import { useState } from "react"
import { ExternalLink } from "lucide-react"
import { call, openCodeg, LOCAL_CODEG, type CodegLink, type Hall } from "./api"
import { Err } from "./ui"
import { sessionDestination } from "./navigation"

const WHY: Record<string, string> = {
  not_configured: "这个堂没有配置网页版 Codeg，只能用桌面版链接。",
  unknown_session: "Codeg 看不到这个会话（工作目录或智能体配置目录不同）。",
  unreachable: "连不上 Codeg。",
  unsupported_agent: "这种智能体的会话不在 Codeg 里打开。",
  bad_session_id: "会话 id 不合规，不能做链接。",
}

// Asked on click, not when the page opens: finding the session may make Codeg
// add a row for it.
export function OpenInCodeg({
  hall,
  agent,
  sessionId,
  running,
  label,
}: {
  hall: Hall
  agent?: string
  sessionId: string
  running?: boolean
  label?: string
}) {
  const [link, setLink] = useState<CodegLink | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  async function openWeb(path: string) {
    const entry = await openCodeg(hall ?? LOCAL_CODEG)
    window.location.assign(sessionDestination(entry.url, path, window.location.href))
  }
  return (
    <div className="row">
      <button
        disabled={running || busy}
        title={running ? "运行中不能在 Codeg 里打开：等它结束" : undefined}
        onClick={async () => {
          setError(null)
          setBusy(true)
          try {
            const result = agent
              ? await call<CodegLink>(hall, "cross", "codeg_session", { agent, sessionId })
              : await call<CodegLink>(hall, "cross", "origin_session_link", { sessionId })
            setLink(result)
            if (label && result.webPath) await openWeb(result.webPath)
          } catch (e) {
            setError(e instanceof Error ? e.message : String(e))
          } finally {
            setBusy(false)
          }
        }}
      >
        <ExternalLink size={14} />
        {label ?? "在 Codeg 中打开"}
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
            onClick={async (event) => {
              event.preventDefault()
              try {
                await openWeb(link.webPath!)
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
