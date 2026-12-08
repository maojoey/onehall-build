import { readFileSync } from "node:fs"
import { resolve } from "node:path"
import { codegReturn, sessionDestination } from "./navigation"

it("resumes a Codeg session on the selected machine without accepting an external redirect", () => {
  expect(codegReturn("?returnTo=%2Fworkspace%3Fsession%3Dabc", "https://intel.example")).toBe("/workspace?session=abc")
  for (const path of ["https://evil.example/", "//evil.example/", "/\\evil.example/", "/_hall/", "/_hall/b/other/"]) {
    expect(codegReturn("?returnTo=" + encodeURIComponent(path), "https://intel.example")).toBeNull()
  }
})

it("carries the conversation through a host handoff and opens it directly on the current host", () => {
  const path = "/workspace?folderId=4&conversationId=7&agent=codex"
  const base = "https://hq.example/_hall/"
  expect(sessionDestination("/", path, base)).toBe("https://hq.example" + path)
  const handoff = new URL(sessionDestination("https://branch.example/_hall/auth/handoff#ticket", path, base))
  expect(handoff.origin + handoff.pathname).toBe("https://branch.example/_hall/auth/handoff")
  expect(handoff.hash).toBe("#ticket")
  expect(handoff.search).toBe(path.slice(path.indexOf("?")))
})

it("finishes a ticket exchange before opening the requested conversation", async () => {
  const html = readFileSync(resolve("gateway/handoff.html"), "utf8")
  const script = html.match(/<script[^>]*>([\s\S]*?)<\/script>/)![1]
  const ticket = "a".repeat(32)
  const search = "?folderId=4&conversationId=7&agent=codex"
  const location = { pathname: "/_hall/auth/handoff", hash: "#" + ticket, search, replace: vi.fn() }
  const fetch = vi.fn().mockResolvedValue(new Response(null, { status: 204 }))
  await new Function("location", "history", "fetch", "return " + script.trim())(location, { replaceState() {} }, fetch)
  expect(JSON.parse(fetch.mock.calls[0][1].body)).toEqual({ ticket })
  expect(location.replace).toHaveBeenCalledWith("/workspace" + search)
})
