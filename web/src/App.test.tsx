import { render, screen, waitFor } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { App } from "./App"
import { url } from "./api"
import { formatTime, statusLabel } from "./ui"

type Handler = (path: string, init?: RequestInit) => unknown
function serve(h: Handler) {
  const calls: { path: string; body: unknown }[] = []
  vi.stubGlobal(
    "fetch",
    vi.fn(async (path: string, init?: RequestInit) => {
      calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : null })
      const r = h(path, init)
      if (r instanceof Response) return r
      return new Response(JSON.stringify(r), { status: 200 })
    })
  )
  return calls
}
const signedOut = () => new Response('{"message":"请先登录"}', { status: 401 })

afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

describe("api paths", () => {
  it("goes to this hall or through the head hall to a branch", () => {
    expect(url(null, "cross", "grants")).toBe("/_hall/cross/grants")
    expect(url("北京 堂", "api", "x")).toBe("/_hall/b/%E5%8C%97%E4%BA%AC%20%E5%A0%82/api/x")
  })
})

describe("login", () => {
  it("shows the number and name of the branch in a bookmarked login page", async () => {
    window.history.replaceState(null, "", "/_hall/b/registered-id/")
    serve((path) => {
      if (path === "/_hall/auth/me") return signedOut()
      if (path === "/_hall/auth/login_info/registered-id") return { name: "MacBook Pro", number: "03" }
      return new Response(null, { status: 404 })
    })
    render(<App />)
    expect(await screen.findByText("03 · MacBook Pro")).toBeInTheDocument()
  })

  it("shows the login form when there is no session, and enters after login", async () => {
    let signedIn = false
    serve((p) => {
      if (p === "/_hall/auth/me") return signedIn ? { hall: null, branch: null } : signedOut()
      if (p === "/_hall/auth/login") {
        signedIn = true
        return { ok: true }
      }
      if (p === "/_hall/gateway/branches") return { self: { name: "总堂", role: "hq" }, branches: [] }
      return []
    })
    render(<App />)
    const pw = await screen.findByPlaceholderText("口令")
    await userEvent.type(pw, "secret")
    await userEvent.click(screen.getByText("登录"))
    expect(await screen.findByText("登记成员")).toBeInTheDocument()
  })

  it("shows a wrong password", async () => {
    serve((p) => {
      if (p === "/_hall/auth/me") return signedOut()
      return new Response('{"message":"口令不对"}', { status: 401 })
    })
    render(<App />)
    await userEvent.type(await screen.findByPlaceholderText("口令"), "x")
    await userEvent.click(screen.getByText("登录"))
    expect(await screen.findByText("口令不对")).toBeInTheDocument()
  })
})

describe("signed in", () => {
  const branches = {
    self: { name: "总堂", role: "hq" },
    branches: [
      { hallId: "a", name: "北京", enabled: true, online: true },
      { hallId: "b", name: "上海", enabled: true, online: false },
    ],
  }
  function setup() {
    return serve((p) => {
      if (p === "/_hall/auth/me") return { hall: null, branch: null }
      if (p === "/_hall/gateway/branches") return branches
      if (p.endsWith("/cross/halls")) return branches.branches
      if (p.endsWith("/cross/members")) return [{ name: "小青" }]
      if (p.endsWith("/cross/grants"))
        return [{ grantId: "g1", originHall: "北京", originMember: "*", tier: "workspace", revision: 1, revokedAt: null }]
      return []
    })
  }

  it("marks an offline branch and cannot choose it", async () => {
    setup()
    render(<App />)
    const off = await screen.findByRole("button", { name: /上海/ })
    expect(off).toBeDisabled()
    expect(off).toHaveTextContent("离线")
  })

  it("reads a branch's data through the head hall", async () => {
    const calls = setup()
    render(<App />)
    await userEvent.click(await screen.findByRole("button", { name: /北京/ }))
    await waitFor(() => expect(calls.some((c) => c.path === "/_hall/b/%E5%8C%97%E4%BA%AC/api/hall_list_members")).toBe(true))
    expect(window.location.pathname).toBe("/_hall/b/a/")
  })

  it("opens a branch by its stable id after a rename", async () => {
    window.history.replaceState(null, "", "/_hall/b/a/")
    const calls = serve((p) => {
      if (p === "/_hall/auth/me") return { hall: null, branch: null }
      if (p === "/_hall/gateway/branches") return {
        ...branches,
        branches: [{ hallId: "a", name: "新分堂", enabled: true, online: true }],
      }
      return []
    })
    render(<App />)
    await waitFor(() => expect(calls.some(({ path }) => path === "/_hall/b/%E6%96%B0%E5%88%86%E5%A0%82/api/hall_list_members")).toBe(true))
    expect(calls.some(({ path }) => path === "/_hall/api/hall_list_members")).toBe(false)
  })

  it("lists a grant with its tier and sends the tier on a new one", async () => {
    const calls = setup()
    render(<App />)
    await userEvent.click(await screen.findByText("授权"))
    expect(await screen.findByText("工作区")).toBeInTheDocument()
    await userEvent.selectOptions(screen.getByDisplayValue("选择堂"), "北京")
    await userEvent.selectOptions(screen.getByDisplayValue("选择成员"), await screen.findByRole("option", { name: "小青" }))
    await userEvent.selectOptions(screen.getByDisplayValue("北京"), "上海")
    expect(screen.getAllByRole("button", { name: "授权" }).at(-1)).toBeDisabled()
    await userEvent.selectOptions(screen.getByDisplayValue("选择成员"), "*")
    await userEvent.selectOptions(screen.getByDisplayValue("全部"), "workspace")
    await userEvent.click(screen.getAllByRole("button", { name: "授权" }).at(-1)!)
    await waitFor(() =>
      expect(calls.find((c) => c.path === "/_hall/cross/grant")?.body).toEqual({
        originHall: "上海",
        originMember: "*",
        tier: "workspace",
      })
    )
  })

  it("adds a branch and shows its join code once; a branch pastes a code to join", async () => {
    const calls = serve((p) => {
      if (p === "/_hall/auth/me") return { hall: null, branch: null }
      if (p === "/_hall/gateway/branches") return branches
      if (p.endsWith("/cross/invite")) return { hallId: "h1", code: "oh1.abc" }
      if (p.endsWith("/cross/join")) return { hq: "总堂", name: "mac" }
      if (p.endsWith("/cross/peers")) return [{ hallId: "h0", name: "win", enabled: true }]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("分堂"))
    await userEvent.type(await screen.findByPlaceholderText("例如 mac"), "mac")
    await userEvent.click(screen.getByRole("button", { name: "添加分堂" }))
    expect(await screen.findByDisplayValue("oh1.abc")).toBeInTheDocument()
    const invite = calls.find((c) => c.path.endsWith("/cross/invite"))?.body as Record<string, string>
    expect(invite.name).toBe("mac")
    expect(invite.tier).toBe("all")
    expect(invite.url).toBe(window.location.origin)
    await userEvent.click(screen.getByRole("button", { name: "已抄好" }))
    expect(screen.queryByDisplayValue("oh1.abc")).toBeNull()
    await userEvent.type(screen.getByPlaceholderText("oh1...."), "oh1.zzz")
    await userEvent.click(screen.getByRole("button", { name: "加入" }))
    expect(await screen.findByText(/已加入总堂 总堂/)).toBeInTheDocument()
    expect(calls.find((c) => c.path.endsWith("/cross/join"))?.body).toEqual({ code: "oh1.zzz" })
  })

  it("edits a member through hall_update_member", async () => {
    const calls = serve((p) => {
      if (p === "/_hall/auth/me") return { hall: null, branch: null }
      if (p === "/_hall/gateway/branches") return branches
      if (p.endsWith("/api/hall_list_members"))
        return [{ memberId: "m1", name: "老名", role: "worker", engine: "codex", cwd: "/w", enabled: true, revision: 3 }]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByRole("button", { name: "修改" }))
    const name = await screen.findByDisplayValue("老名")
    await userEvent.clear(name)
    await userEvent.type(name, "新名")
    await userEvent.click(screen.getByRole("button", { name: "保存" }))
    await waitFor(() =>
      expect(calls.find((c) => c.path.endsWith("/api/hall_update_member"))?.body).toEqual({
        memberId: "m1",
        expectedRevision: 3,
        draft: { name: "新名", role: "worker", engine: "codex" },
      })
    )
  })

  describe("open in Codeg", () => {
    const task = { taskId: "t1", memberId: "m", title: "做点事", status: "succeeded", revision: 1, updatedAt: "2026-11-26T00:00:00Z" }
    function serveTask(status: string, link: unknown) {
      return serve((p) => {
        if (p === "/_hall/auth/me") return { hall: null, branch: null }
        if (p === "/_hall/gateway/branches") return { ...branches, localCodeg: true }
        if (p.endsWith("/api/hall_list_tasks")) return [{ ...task, status }]
        if (p.endsWith("/api/hall_get_task"))
          return { title: "做点事", description: "d", status, results: [], history: [], runtimes: [{ attemptId: "a1", stage: "terminal", externalSessionId: "ae07706d-d241", agent: "claude_code" }] }
        if (p.endsWith("/cross/codeg_session")) return link
        return []
      })
    }

    it("asks Codeg only when clicked, then offers the desktop link and the web page", async () => {
      const calls = serveTask("succeeded", {
        deepLink: "codeg://session/ae07706d-d241",
        webPath: "/workspace?folderId=2&conversationId=2&agent=claude_code",
        state: "ready",
        reason: "",
      })
      render(<App />)
      await userEvent.click(await screen.findByText("任务"))
      await userEvent.click(await screen.findByText("做点事"))
      const open = await screen.findByRole("button", { name: "在 Codeg 中打开" })
      expect(calls.some((c) => c.path.endsWith("/codeg_session"))).toBe(false)
      await userEvent.click(open)
      expect(await screen.findByRole("link", { name: "桌面版 Codeg" })).toHaveAttribute("href", "codeg://session/ae07706d-d241")
      expect(screen.getByRole("link", { name: "网页版 Codeg" })).toHaveAttribute("href", "/workspace?folderId=2&conversationId=2&agent=claude_code")
      expect(calls.find((c) => c.path === "/_hall/cross/codeg_session")?.body).toEqual({ agent: "claude_code", sessionId: "ae07706d-d241" })
    })

    it("is disabled while the task is running", async () => {
      serveTask("running", {})
      render(<App />)
      await userEvent.click(await screen.findByText("任务"))
      await userEvent.click(await screen.findByText("做点事"))
      expect(await screen.findByRole("button", { name: "在 Codeg 中打开" })).toBeDisabled()
    })

    it("says why when Codeg does not see the session", async () => {
      serveTask("succeeded", { deepLink: null, webPath: null, state: "unknown_session", reason: "x" })
      render(<App />)
      await userEvent.click(await screen.findByText("任务"))
      await userEvent.click(await screen.findByText("做点事"))
      await userEvent.click(await screen.findByRole("button", { name: "在 Codeg 中打开" }))
      expect(await screen.findByText(/Codeg 看不到这个会话/)).toBeInTheDocument()
      expect(screen.queryByRole("link", { name: "桌面版 Codeg" })).toBeNull()
    })

    it("offers to enter this hall's own Codeg when it has one", async () => {
      const calls = serveTask("succeeded", {})
      render(<App />)
      const btn = await screen.findByRole("button", { name: "打开 Codeg" })
      vi.stubGlobal("location", { assign: vi.fn() })
      await userEvent.click(btn)
      await waitFor(() => expect(calls.find((c) => c.path === "/_hall/gateway/open")?.body).toEqual({ branch: "@local" }))
    })
  })
})

describe("wording", () => {
  it("speaks Chinese for statuses and shows recent times as relative", () => {
    expect(statusLabel("succeeded")).toBe("成功")
    expect(statusLabel("awaiting_permission")).toBe("等待主人")
    expect(statusLabel("something_new")).toBe("something_new")
    const now = Date.parse("2026-11-26T12:00:00Z")
    expect(formatTime("2026-11-26T11:57:00Z", now).text).toBe("3 分钟前")
    expect(formatTime("2026-11-10T11:57:00Z", now).text).toMatch(/^2026/)
  })
})

describe("dispatch members", () => {
  it("offers the target hall's members in a dropdown", async () => {
    const calls = serve((p) => {
      if (p === "/_hall/auth/me") return { hall: null, branch: null }
      if (p === "/_hall/gateway/branches") return { self: { name: "总堂", role: "hq" }, branches: [] }
      if (p.endsWith("/cross/halls")) return [{ name: "北京", online: true }]
      if (p.endsWith("/cross/members"))
        return [{ memberId: "m1", name: "小李", role: "worker", engine: "codex", isHead: false }]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("派活"))
    await screen.findByRole("option", { name: "北京" })
    await userEvent.selectOptions(screen.getAllByRole("combobox")[0], "北京")
    expect(await screen.findByRole("option", { name: "小李 · Codex" })).toBeInTheDocument()
    expect(calls.find((c) => c.path === "/_hall/cross/members")?.body).toEqual({ hall: "北京" })
  })
})

describe("tasks and files", () => {
  const base = (p: string): unknown => {
    if (p === "/_hall/auth/me") return { hall: null, branch: null }
    if (p === "/_hall/gateway/branches") return { self: { name: "总堂", role: "hq" }, branches: [{ hallId: "a", name: "北京", enabled: true, online: true }] }
    if (p.endsWith("/api/hall_list_members"))
      return [{ memberId: "m1", name: "小李", role: "worker", engine: "claude_code", cwd: "/w", enabled: true, revision: 1 }]
    return undefined
  }

  it("creates a task for a member of this hall", async () => {
    const calls = serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/task_create")) return { taskId: "t9" }
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("任务"))
    await screen.findByRole("option", { name: "小李 · Claude Code" })
    await userEvent.type(screen.getByPlaceholderText("任务标题"), "整理文档")
    await userEvent.type(screen.getByPlaceholderText("要做什么"), "把 README 改好")
    await userEvent.click(screen.getByRole("button", { name: "新建任务" }))
    await waitFor(() =>
      expect(calls.find((c) => c.path === "/_hall/cross/task_create")?.body).toEqual({
        memberId: "m1",
        title: "整理文档",
        body: "把 README 改好",
        uploads: [],
      })
    )
  })

  it("makes a task on a branch through that branch's route", async () => {
    const calls = serve((p) => base(p) ?? (p.endsWith("/task_create") ? { taskId: "t1" } : []))
    render(<App />)
    await userEvent.click(await screen.findByRole("button", { name: /北京/ }))
    await userEvent.click(await screen.findByText("任务"))
    await screen.findByRole("option", { name: "小李 · Claude Code" })
    await userEvent.type(screen.getByPlaceholderText("任务标题"), "t")
    await userEvent.click(screen.getByRole("button", { name: "新建任务" }))
    await waitFor(() => expect(calls.some((c) => c.path === "/_hall/b/%E5%8C%97%E4%BA%AC/cross/task_create")).toBe(true))
  })

  it("offers 处理 for an interrupted run that could not be proven gone, also on a branch", async () => {
    vi.stubGlobal("confirm", () => true)
    const calls = serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/api/hall_list_tasks"))
        return [
          { taskId: "t1", memberId: "m1", title: "被打断的", status: "interrupted", revision: 3, updatedAt: "2026-11-28T00:00:00Z" },
          { taskId: "t2", memberId: "m1", title: "别的", status: "interrupted", revision: 3, updatedAt: "2026-11-28T00:00:00Z" },
        ]
      if (p.endsWith("/cross/orphans")) return ["t1"]
      if (p.endsWith("/cross/resolve_orphan")) return { how: "released_by_owner" }
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByRole("button", { name: /北京/ }))
    await userEvent.click(await screen.findByText("任务"))
    await screen.findByText("被打断的")
    // One button, for the one that is stuck.
    const buttons = await screen.findAllByRole("button", { name: "处理" })
    expect(buttons).toHaveLength(1)
    await userEvent.click(buttons[0])
    await waitFor(() =>
      expect(calls.find((c) => c.path === "/_hall/b/%E5%8C%97%E4%BA%AC/cross/resolve_orphan")?.body).toEqual({ taskId: "t1" })
    )
  })

  it("holds the button while a file is going up, then sends its upload id", async () => {
    const calls = serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/upload_create")) return { uploadId: "u1", offset: 0, size: 3, status: "open" }
      if (p.endsWith("/cross/upload_complete")) return { uploadId: "u1", offset: 3, size: 3, status: "complete" }
      if (p.endsWith("/cross/task_create")) return { taskId: "t2" }
      return []
    })
    // The byte route: answered by a fake XHR.
    class FakeXhr {
      upload: { onprogress: ((e: { loaded: number }) => void) | null } = { onprogress: null }
      status = 0
      responseText = ""
      onload: (() => void) | null = null
      onerror: (() => void) | null = null
      onabort: (() => void) | null = null
      withCredentials = false
      url = ""
      open(_m: string, url: string) {
        this.url = url
      }
      send(body: Blob) {
        this.upload.onprogress?.({ loaded: body.size })
        this.status = 200
        this.responseText = JSON.stringify({ offset: body.size })
        queueMicrotask(() => this.onload?.())
      }
      abort() {
        this.onabort?.()
      }
    }
    vi.stubGlobal("XMLHttpRequest", FakeXhr)
    render(<App />)
    await userEvent.click(await screen.findByText("任务"))
    await screen.findByRole("option", { name: "小李 · Claude Code" })
    await userEvent.type(screen.getByPlaceholderText("任务标题"), "带文件")
    await userEvent.upload(screen.getByTestId("file-input"), new File(["abc"], "a.txt"))
    expect(await screen.findByText("已传完")).toBeInTheDocument()
    await userEvent.click(screen.getByRole("button", { name: "新建任务" }))
    await waitFor(() => expect((calls.find((c) => c.path.endsWith("/cross/task_create"))?.body as { uploads: string[] }).uploads).toEqual(["u1"]))
  })

  it("selects a member from the shared team roster and dispatches to that hall", async () => {
    const calls = serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/halls")) return [{ name: "北京", online: true }, { name: "上海", online: false }]
      if (p.endsWith("/cross/members")) return [{ name: "小王", engine: "codex" }]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("团队"))
    expect(await screen.findByText("分堂离线")).toBeInTheDocument()
    await userEvent.click(await screen.findByRole("button", { name: "选用 小王" }))
    await userEvent.type(screen.getAllByRole("textbox")[0]!, "团队验收")
    await userEvent.click(screen.getByRole("button", { name: "派出" }))
    await waitFor(() => expect(calls.find((c) => c.path.endsWith("/cross/dispatch"))?.body)
      .toMatchObject({ targetHall: "北京", targetMember: "小王", title: "团队验收" }))
    expect(calls.some((c) => c.path.endsWith("/cross/members") && JSON.stringify(c.body).includes("上海"))).toBe(false)
  })

  it("traces a receipt by its origin and request id on the receiving hall", async () => {
    const calls = serve((path) => {
      const b = base(path)
      if (b !== undefined) return b
      if (path.endsWith("/cross/outbox")) return [{ requestId: "order-7", targetHall: "北京", title: "查回执",
        originMember: "codeg", originSession: "source-3", status: "done", result: "已收回结果" }]
      if (path.endsWith("/cross/identity")) return { name: "总堂" }
      if (path.endsWith("/cross/origin_session_link") || path.endsWith("/cross/codeg_session")) {
        return { state: "unknown_session", webPath: null, deepLink: null }
      }
      if (path.endsWith("/cross/received_trace")) return { taskId: "t-7", status: "done", issues: [], attempts: [{
        attemptId: "a-1", member: "执行人", status: "succeeded", session: "session-2", agent: "codex", exitConfirmedAt: "2026-12-07T00:00:00Z", sessionModel: "model-2", output: "实际输出" }] }
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("派活"))
    await userEvent.click(await screen.findByRole("button", { name: "查回执" }))
    expect(await screen.findByText("实际输出")).toBeInTheDocument()
    expect(screen.getByText(/发起会话 source-3/)).toBeInTheDocument()
    expect(screen.getByText(/session-2.*model-2/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole("button", { name: "打开发起会话" }))
    expect(calls.find(c => c.path === url(null, "cross", "origin_session_link"))?.body).toEqual({ sessionId: "source-3" })
    await userEvent.click(screen.getByRole("button", { name: "打开执行会话" }))
    expect(calls.find(c => c.path === url("北京", "cross", "codeg_session"))?.body).toEqual({ agent: "codex", sessionId: "session-2" })
    expect(calls.find(c => c.path === url("北京", "cross", "received_trace"))?.body)
      .toEqual({ requestId: "order-7", originHall: "总堂" })
  })

  it("dispatch sends the finished uploads along", async () => {
    const calls = serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/halls")) return [{ name: "北京", online: true }]
      if (p.endsWith("/cross/members")) return [{ memberId: "x", name: "小王", role: "worker", engine: "codex", isHead: false }]
      if (p.endsWith("/cross/upload_create")) return { uploadId: "u7", offset: 0, size: 1, status: "open" }
      if (p.endsWith("/cross/upload_complete")) return { status: "complete" }
      return []
    })
    class Xhr2 {
      upload = { onprogress: null }
      status = 200
      responseText = '{"offset":1}'
      onload: (() => void) | null = null
      onerror = null
      onabort = null
      withCredentials = false
      open() {}
      send() {
        queueMicrotask(() => this.onload?.())
      }
      abort() {}
    }
    vi.stubGlobal("XMLHttpRequest", Xhr2)
    render(<App />)
    await userEvent.click(await screen.findByText("派活"))
    await screen.findByRole("option", { name: "北京" })
    await userEvent.selectOptions(screen.getAllByRole("combobox")[0], "北京")
    await userEvent.upload(screen.getByTestId("file-input"), new File(["z"], "z.txt"))
    await screen.findByText("已传完")
    const inputs = screen.getAllByRole("textbox")
    await userEvent.type(inputs[0]!, "有附件")
    await userEvent.selectOptions(await screen.findByRole("option", { name: /小王/ }).then((o) => o.parentElement as HTMLSelectElement), "小王")
    await userEvent.click(screen.getByRole("button", { name: "派出" }))
    await waitFor(() => expect((calls.find((c) => c.path === "/_hall/cross/dispatch")?.body as { uploads: string[] }).uploads).toEqual(["u7"]))
  })

  it("lists transfers with progress and a download for a finished one", async () => {
    serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/transfers"))
        return [
          { xferId: "x-1", peer: "北京", direction: "recv", kind: "result", name: "报告.pdf", size: 2097152, status: "complete", reason: "", offset: 2097152, updatedAt: "2026-11-27T00:00:00Z" },
          { xferId: "x-2", peer: "北京", direction: "send", kind: "attachment", name: "big.bin", size: 1048576, status: "active", reason: "", offset: 524288, updatedAt: "2026-11-27T00:00:00Z" },
          { xferId: "x-3", peer: "北京", direction: "recv", kind: "attachment", name: "bad.bin", size: 10, status: "failed", reason: "sha256 不一致（已从头重传一次）", offset: 0, updatedAt: "2026-11-27T00:00:00Z" },
        ]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("文件"))
    expect(await screen.findByText("报告.pdf")).toBeInTheDocument()
    // The received result and the attachment being sent (it is on this hall's disk) both download; a failed one does not.
    expect(screen.getAllByRole("link", { name: /下载/ }).map((a) => a.getAttribute("href"))).toEqual(["/_hall/files/download/x-1", "/_hall/files/download/x-2"])
    expect(screen.getByText("传输中")).toBeInTheDocument()
    expect(screen.getByText(/512 KiB \/ 1\.0 MiB/)).toBeInTheDocument()
    expect(screen.getByText(/sha256 不一致/)).toBeInTheDocument()
    const bars = screen.getAllByRole("progressbar")
    expect(bars.map((b) => b.getAttribute("aria-valuenow"))).toEqual(["100", "50", "0"])
  })

  it("shows download links for result files in the outbox", async () => {
    serve((p) => {
      const b = base(p)
      if (b !== undefined) return b
      if (p.endsWith("/cross/outbox"))
        return [
          {
            requestId: "r1", targetHall: "北京", targetMember: "小王", title: "做报告", status: "done", reason: "", result: "好了",
            resultFiles: JSON.stringify([{ name: "out.zip", path: "/x/out.zip", size: 1536, xferId: "xf-9" }]),
          },
        ]
      return []
    })
    render(<App />)
    await userEvent.click(await screen.findByText("派活"))
    const link = await screen.findByRole("link", { name: /out\.zip/ })
    expect(link).toHaveAttribute("href", "/_hall/files/download/xf-9")
  })
})
