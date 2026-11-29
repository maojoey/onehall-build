import { Uploader, type PutPiece } from "./upload"

// The hall, as the page sees it: JSON calls and byte pieces.
function hall(size: number) {
  const st = { held: 0, created: 0, completes: 0, statuses: 0, puts: [] as number[] }
  vi.stubGlobal(
    "fetch",
    vi.fn(async (path: string, init?: RequestInit) => {
      const body = init?.body ? JSON.parse(String(init.body)) : {}
      const ok = (v: unknown) => new Response(JSON.stringify(v), { status: 200 })
      if (path.endsWith("/cross/upload_create")) {
        st.created += 1
        expect(body.size).toBe(size)
        return ok({ uploadId: "u1", offset: st.held, size, status: "open" })
      }
      if (path.endsWith("/cross/upload_status")) {
        st.statuses += 1
        return ok({ uploadId: "u1", offset: st.held, size, status: "open" })
      }
      if (path.endsWith("/cross/upload_complete")) {
        st.completes += 1
        return ok({ uploadId: "u1", offset: size, size, status: "complete" })
      }
      return new Response("{}", { status: 404 })
    })
  )
  return st
}
afterEach(() => vi.unstubAllGlobals())

const file = (n: number) => new File([new Uint8Array(n)], "big.bin", { lastModified: 1 })
const fast = { backoff: () => 1 }
const done = (u: Uploader) =>
  new Promise<void>((resolve) => {
    const off = u.subscribe(() => {
      if (u.state === "done" || u.state === "error") {
        off()
        resolve()
      }
    })
    if (u.state === "done") resolve()
  })

describe("Uploader", () => {
  it("sends the file in pieces, each at the offset the hall holds, then completes", async () => {
    const st = hall(10)
    const put: PutPiece = async (url, blob) => {
      const off = Number(new URL(url, "http://x").searchParams.get("offset"))
      expect(off).toBe(st.held)
      st.puts.push(off)
      st.held += blob.size
      return { status: 200, body: { offset: st.held } }
    }
    const u = new Uploader(null, file(10), { put, piece: 4, ...fast })
    u.start()
    await done(u)
    expect(u.state).toBe("done")
    expect(st.puts).toEqual([0, 4, 8])
    expect(st.completes).toBe(1)
    expect(u.sent).toBe(10)
  })

  it("goes on by itself after the network drops, from what the hall holds", async () => {
    const st = hall(12)
    let calls = 0
    const put: PutPiece = async (_url, blob) => {
      calls += 1
      if (calls === 2) {
        // Half of this piece arrived, then the connection died.
        st.held += 2
        throw new Error("network")
      }
      st.held += blob.size
      return { status: 200, body: { offset: st.held } }
    }
    const u = new Uploader(null, file(12), { put, piece: 4, ...fast })
    const seen: string[] = []
    u.subscribe(() => seen.push(u.state))
    u.start()
    await done(u)
    expect(u.state).toBe("done")
    expect(seen).toContain("retrying")
    expect(u.retries).toBe(1)
    expect(st.statuses).toBe(1)
    expect(st.held).toBe(12)
  })

  it("takes the offset from a 409 and keeps going", async () => {
    const st = hall(8)
    st.held = 0
    let first = true
    const put: PutPiece = async (_url, blob) => {
      if (first) {
        first = false
        st.held = 4 // another tab wrote the first piece
        return { status: 409, body: { offset: 4 } }
      }
      st.held += blob.size
      return { status: 200, body: { offset: st.held } }
    }
    const u = new Uploader(null, file(8), { put, piece: 4, ...fast })
    u.start()
    await done(u)
    expect(u.state).toBe("done")
    expect(st.held).toBe(8)
  })

  it("pauses without losing its place and resumes", async () => {
    const st = hall(12)
    let release: () => void = () => {}
    const gate = new Promise<void>((r) => (release = r))
    let n = 0
    const put: PutPiece = async (_u, blob, _p, signal) => {
      n += 1
      if (n === 2) {
        await new Promise<void>((_res, rej) => signal.addEventListener("abort", () => rej(new Error("aborted"))))
      }
      if (n === 3) await gate
      st.held += blob.size
      return { status: 200, body: { offset: st.held } }
    }
    const u = new Uploader(null, file(12), { put, piece: 4, ...fast })
    u.start()
    await vi.waitFor(() => expect(n).toBe(2))
    u.pause()
    expect(u.state).toBe("paused")
    u.start()
    release()
    await done(u)
    expect(u.state).toBe("done")
    expect(st.held).toBe(12)
  })

  it("stops with the hall's reason when it refuses the file", async () => {
    hall(5)
    const put: PutPiece = async () => ({ status: 413, body: { error: "太大了" } })
    const u = new Uploader(null, file(5), { put, ...fast })
    u.start()
    await done(u)
    expect(u.state).toBe("error")
    expect(u.error).toBe("太大了")
  })

  it("sends a branch's bytes through the head hall's branch route", async () => {
    hall(3)
    const urls: string[] = []
    const put: PutPiece = async (url, blob) => {
      urls.push(url)
      return { status: 200, body: { offset: blob.size } }
    }
    const u = new Uploader("北京", file(3), { put, ...fast })
    u.start()
    await done(u)
    expect(urls[0]).toBe("/_hall/b/%E5%8C%97%E4%BA%AC/files/upload/u1?offset=0")
  })
})
