// A browser upload the hall can pick up where it stopped: create the upload,
// PUT it in pieces each tagged with the offset it starts at, ask the hall how
// much it holds whenever anything goes wrong, and finish with "complete".
// A dropped network is not an error: it waits and goes on by itself.
import { ApiError, call, filesUrl, type Hall } from "./api"

export const PIECE = 4 * 1024 * 1024

export type UploadState = "waiting" | "uploading" | "retrying" | "paused" | "done" | "error"

export type PieceResult = { status: number; body: unknown }
/** Sends one piece; rejects on a network failure or when aborted. */
export type PutPiece = (
  url: string,
  body: Blob,
  onProgress: (loaded: number) => void,
  signal: AbortSignal
) => Promise<PieceResult>

export const xhrPut: PutPiece = (url, body, onProgress, signal) =>
  new Promise((resolve, reject) => {
    const x = new XMLHttpRequest()
    x.open("PUT", url)
    x.withCredentials = true
    x.upload.onprogress = (e) => onProgress(e.loaded)
    x.onload = () => {
      let parsed: unknown = null
      try {
        parsed = x.responseText ? JSON.parse(x.responseText) : null
      } catch {
        parsed = x.responseText
      }
      resolve({ status: x.status, body: parsed })
    }
    x.onerror = () => reject(new Error("network"))
    x.onabort = () => reject(new Error("aborted"))
    signal.addEventListener("abort", () => x.abort(), { once: true })
    if (signal.aborted) return x.abort()
    x.send(body)
  })

type View = { uploadId: string; offset: number; size: number; status: string }

export type Options = {
  put?: PutPiece
  piece?: number
  /** Milliseconds to wait before asking again after a failure. */
  backoff?: (attempt: number) => number
}

const defaultBackoff = (n: number) => Math.min(1000 * 2 ** Math.min(n, 4), 10_000)

export class Uploader {
  state: UploadState = "waiting"
  /** Bytes the hall holds (confirmed) plus what the piece in flight has sent. */
  sent = 0
  error: string | null = null
  uploadId: string | null = null
  retries = 0
  private confirmed = 0
  private listeners = new Set<() => void>()
  private abort: AbortController | null = null
  private running = false
  private waiter: ReturnType<typeof setTimeout> | null = null
  private wake: (() => void) | null = null
  private put: PutPiece
  private piece: number
  private backoff: (n: number) => number

  constructor(
    readonly hall: Hall,
    readonly file: File,
    opts: Options = {}
  ) {
    this.put = opts.put ?? xhrPut
    this.piece = opts.piece ?? PIECE
    this.backoff = opts.backoff ?? defaultBackoff
  }

  get total() {
    return this.file.size
  }
  subscribe(fn: () => void) {
    this.listeners.add(fn)
    return () => void this.listeners.delete(fn)
  }
  private set(state: UploadState, error: string | null = null) {
    this.state = state
    this.error = error
    this.emit()
  }
  private emit() {
    this.listeners.forEach((f) => f())
  }

  /** Starts, or goes on after a pause. */
  start() {
    if (this.running || this.state === "done") return
    this.running = true
    this.abort = new AbortController()
    this.set("uploading")
    const mine = this.abort
    void this.run(mine.signal).finally(() => {
      if (this.abort === mine) this.running = false
    })
  }
  pause() {
    if (this.state === "done" || this.state === "error") return
    this.abort?.abort()
    this.wake?.()
    this.running = false
    this.set("paused")
  }
  /** Gives the upload up (and tells the hall to drop what it holds). */
  async cancel() {
    this.abort?.abort()
    this.wake?.()
    const id = this.uploadId
    this.running = false
    this.set("error", "已移除")
    if (id) await call(this.hall, "cross", "upload_cancel", { uploadId: id }).catch(() => undefined)
  }

  private clientKey() {
    return `${this.file.name}|${this.file.size}|${this.file.lastModified}`
  }

  private sleep(ms: number, signal: AbortSignal) {
    return new Promise<void>((resolve) => {
      this.wake = resolve
      this.waiter = setTimeout(resolve, ms)
      signal.addEventListener("abort", () => resolve(), { once: true })
    }).finally(() => {
      if (this.waiter) clearTimeout(this.waiter)
      this.waiter = null
      this.wake = null
    })
  }

  private async view(): Promise<View> {
    if (!this.uploadId) {
      const v = await call<View>(this.hall, "cross", "upload_create", {
        name: this.file.name,
        size: this.file.size,
        clientKey: this.clientKey(),
      })
      this.uploadId = v.uploadId
      return v
    }
    return call<View>(this.hall, "cross", "upload_status", { uploadId: this.uploadId })
  }

  private async run(signal: AbortSignal) {
    let attempt = 0
    // What the hall holds is the truth; every failure comes back to ask it.
    let needAsk = true
    while (!signal.aborted) {
      try {
        if (needAsk) {
          const v = await this.view()
          if (v.status === "complete") break
          this.confirmed = v.offset
          this.sent = v.offset
          this.emit()
          needAsk = false
        }
        if (this.confirmed >= this.file.size) {
          await call(this.hall, "cross", "upload_complete", { uploadId: this.uploadId })
          break
        }
        const from = this.confirmed
        const to = Math.min(from + this.piece, this.file.size)
        const r = await this.put(
          filesUrl(this.hall, `upload/${this.uploadId}?offset=${from}`),
          this.file.slice(from, to),
          (loaded) => {
            this.sent = from + loaded
            this.emit()
          },
          signal
        )
        if (signal.aborted) return
        const off = (r.body as { offset?: number } | null)?.offset
        if (r.status === 200 && typeof off === "number") {
          this.confirmed = off
          this.sent = off
          attempt = 0
          if (this.state !== "uploading") this.set("uploading")
          else this.emit()
        } else if (r.status === 409 && typeof off === "number") {
          this.confirmed = off
          this.sent = off
        } else if (r.status >= 500 || r.status === 408 || r.status === 429 || r.status === 400) {
          throw new Error(`temporary ${r.status}`)
        } else {
          const why = (r.body as { error?: string; message?: string } | null)?.error ?? `上传失败（${r.status}）`
          this.set("error", why)
          return
        }
      } catch (e) {
        if (signal.aborted) return
        if (e instanceof ApiError && e.status >= 400 && e.status < 500 && e.status !== 408 && e.status !== 429) {
          this.set("error", e.message)
          return
        }
        // Network or hall trouble: wait, then ask where things stand.
        this.retries += 1
        needAsk = true
        this.set("retrying")
        await this.sleep(this.backoff(attempt++), signal)
        if (signal.aborted) return
        this.set("uploading")
      }
    }
    if (signal.aborted) return
    this.sent = this.file.size
    this.set("done")
  }
}
