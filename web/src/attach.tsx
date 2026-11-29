import { useEffect, useReducer, useRef, useState } from "react"
import { Paperclip, Pause, Play, X } from "lucide-react"
import type { Hall } from "./api"
import { Badge } from "./ui"
import { Uploader, type Options, type UploadState } from "./upload"

export function sizeLabel(n: number): string {
  if (n < 1024) return `${n} B`
  const units = ["KiB", "MiB", "GiB", "TiB"]
  let v = n / 1024
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v >= 100 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`
}

const STATE: Record<UploadState, [string, "ok" | "info" | "warn" | "bad" | "neutral"]> = {
  waiting: ["等待", "neutral"],
  uploading: ["上传中", "info"],
  retrying: ["网络断了，自动重试", "warn"],
  paused: ["已暂停", "warn"],
  done: ["已传完", "ok"],
  error: ["失败", "bad"],
}

export function Progress({ value, total }: { value: number; total: number }) {
  const pct = total > 0 ? Math.min(100, Math.floor((value / total) * 100)) : 100
  return (
    <div className="bar" role="progressbar" aria-valuenow={pct} aria-valuemin={0} aria-valuemax={100}>
      <div style={{ width: `${pct}%` }} />
    </div>
  )
}

function Row({ up, remove }: { up: Uploader; remove: () => void }) {
  const [, bump] = useReducer((n: number) => n + 1, 0)
  useEffect(() => up.subscribe(bump), [up])
  const [label, tone] = STATE[up.state]
  return (
    <div className="file-row">
      <div className="grow">
        <div className="row">
          <strong className="wrap">{up.file.name}</strong>
          <span className="sub">
            {sizeLabel(up.sent)} / {sizeLabel(up.total)}
          </span>
          <Badge tone={tone}>{label}</Badge>
        </div>
        <Progress value={up.sent} total={up.total} />
        {up.state === "error" && up.error && <p className="err">{up.error}</p>}
      </div>
      <div className="row">
        {(up.state === "uploading" || up.state === "retrying") && (
          <button className="sm" aria-label={`暂停 ${up.file.name}`} onClick={() => up.pause()}>
            <Pause size={14} />
            暂停
          </button>
        )}
        {up.state === "paused" && (
          <button className="sm" aria-label={`继续 ${up.file.name}`} onClick={() => up.start()}>
            <Play size={14} />
            继续
          </button>
        )}
        <button className="sm" aria-label={`移除 ${up.file.name}`} onClick={remove}>
          <X size={14} />
        </button>
      </div>
    </div>
  )
}

/**
 * Files to attach: each goes up to `hall` in resumable pieces as soon as it
 * is chosen. `onChange` gets the ids of the finished ones and whether any is
 * still on its way.
 */
export function Attach({
  hall,
  onChange,
  options,
  reset,
}: {
  hall: Hall
  onChange: (ids: string[], busy: boolean) => void
  options?: Options
  /** Change this to clear the list (after the form was sent). */
  reset?: number
}) {
  const [ups, setUps] = useState<Uploader[]>([])
  const input = useRef<HTMLInputElement>(null)
  const [, bump] = useReducer((n: number) => n + 1, 0)
  const cb = useRef(onChange)
  useEffect(() => {
    cb.current = onChange
  })
  const live = useRef<Uploader[]>([])
  useEffect(() => {
    live.current = ups
  }, [ups])
  // Sent: the list starts over. Finished files belong to the work now; what
  // is still going up is dropped.
  useEffect(() => {
    setUps((old) => {
      old.filter((u) => u.state !== "done").forEach((u) => void u.cancel())
      return []
    })
  }, [reset])
  // Leaving the page stops what is going up; choosing the file again goes on.
  useEffect(() => () => live.current.forEach((u) => u.state !== "done" && u.pause()), [])
  useEffect(() => {
    const report = () => {
      const ids = ups.filter((u) => u.state === "done" && u.uploadId).map((u) => u.uploadId!)
      const busy = ups.some((u) => u.state !== "done" && u.state !== "error")
      cb.current(ids, busy)
      bump()
    }
    report()
    const offs = ups.map((u) => u.subscribe(report))
    return () => offs.forEach((f) => f())
  }, [ups])
  const add = (files: FileList | null) => {
    if (!files) return
    const made = Array.from(files).map((f) => new Uploader(hall, f, options))
    made.forEach((u) => u.start())
    setUps((old) => [...old, ...made])
    if (input.current) input.current.value = ""
  }
  return (
    <div className="stack" style={{ gap: 10 }}>
      <div className="row">
        <input ref={input} type="file" multiple hidden data-testid="file-input" onChange={(e) => add(e.target.files)} />
        <button type="button" className="sm" onClick={() => input.current?.click()}>
          <Paperclip size={14} />
          添加文件
        </button>
        <span className="sub">大文件也可以，断网后会自动接着传。</span>
      </div>
      {ups.map((u, i) => (
        <Row
          key={i}
          up={u}
          remove={() => {
            void u.cancel()
            setUps((old) => old.filter((x) => x !== u))
          }}
        />
      ))}
    </div>
  )
}
