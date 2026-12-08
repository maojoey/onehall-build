import { existsSync, readFileSync } from "node:fs"
import { resolve } from "node:path"

// Run the actual gateway asset against a browser document. Removing the
// gateway identity must break these assertions even if Codeg changes title.
const asset = resolve(process.cwd(), "gateway/identity.js")
const script = existsSync(asset) ? readFileSync(asset, "utf8") : ""
const identity = {
  hallId: "intel-registered-id", name: "IntelMac", number: "01",
  online: true, isolated: true, managementUrl: "/_hall/b/intel-registered-id/",
}

function boot(value = identity) {
  document.title = "Project A - Codeg"
  document.body.innerHTML = '<main><textarea aria-label="Draft"></textarea></main>'
  const config = document.createElement("script")
  config.id = "onehall-identity-data"
  config.type = "application/json"
  config.textContent = JSON.stringify(value)
  document.body.append(config)
  new Function("window", "document", script)(window, document)
}

afterEach(() => {
  window.dispatchEvent(new Event("pagehide"))
  document.body.replaceChildren()
  document.head.querySelectorAll('[data-onehall-identity], #onehall-identity-icon').forEach((e) => e.remove())
  vi.unstubAllGlobals()
})

it("keeps the machine first after Codeg changes its project title without touching the draft", async () => {
  boot()
  expect(document.title).toBe("01 IntelMac · Project A - Codeg")
  const draft = document.querySelector("textarea")!
  draft.value = "unsent on Intel"
  document.title = "Project B - Codeg"
  await vi.waitFor(() => expect(document.title).toBe("01 IntelMac · Project B - Codeg"))
  expect(draft.value).toBe("unsent on Intel")
  expect(document.querySelector('#onehall-identity-bar')?.textContent).toContain("当前操作：01 IntelMac")
  const link = document.querySelector<HTMLAnchorElement>('#onehall-identity-bar a')!
  expect(link.pathname).toBe("/_hall/b/intel-registered-id/")
  const svg = decodeURIComponent(document.querySelector<HTMLLinkElement>('#onehall-identity-icon')!.href.split(",")[1])
  expect(svg).toContain(">01</text>")
})

it("renders a machine name as text and keeps the same color after a rename", () => {
  boot({ ...identity, name: '<img src=x onerror="alert(1)">' })
  const first = document.querySelector<HTMLElement>('#onehall-identity-bar')!
  expect(first.textContent).toContain('<img src=x onerror="alert(1)">')
  expect(first.querySelector("img")).toBeNull()
  const color = first.style.getPropertyValue("--onehall-color")
  expect(color).not.toBe("")
  window.dispatchEvent(new Event("pagehide"))
  document.body.replaceChildren()
  boot({ ...identity, name: "Renamed" })
  expect(document.querySelector<HTMLElement>('#onehall-identity-bar')!.style.getPropertyValue("--onehall-color")).toBe(color)
})

it("marks the connection unverified on network errors and rejects a different backend identity", async () => {
  let next: unknown = { ...identity, hallId: "wrong-machine", name: "Windows" }
  vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify(next))))
  boot()
  window.dispatchEvent(new Event("focus"))
  await vi.waitFor(() => expect(document.querySelector('#onehall-identity-bar')?.textContent).toContain("机器身份不一致"))
  expect(document.querySelector('#onehall-identity-shield')).not.toBeNull()
  expect(document.title).toContain("01 IntelMac")
  expect(document.title).not.toContain("Windows")
  next = identity
  window.dispatchEvent(new Event("focus"))
  await vi.waitFor(() => expect(document.querySelector('#onehall-identity-shield')).toBeNull())
  vi.stubGlobal("fetch", vi.fn(async () => { throw new Error("offline") }))
  window.dispatchEvent(new Event("focus"))
  await vi.waitFor(() => expect(document.querySelector('#onehall-identity-bar')?.textContent).toContain("连接未核实"))
})

it("does not label a shared-cookie page as isolated or create the bar twice", () => {
  boot({ ...identity, isolated: false })
  expect(document.querySelector('#onehall-identity-bar')?.textContent).toContain("同址切换：请勿多堂并开")
  new Function("window", "document", script)(window, document)
  expect(document.querySelectorAll('#onehall-identity-bar')).toHaveLength(1)
})

it("changes the badge only when a poll reports a different status", async () => {
  vi.useFakeTimers()
  let online = true
  const fetch = vi.fn(async () => new Response(JSON.stringify({ ...identity, online })))
  vi.stubGlobal("fetch", fetch)
  boot()

  const bar = document.querySelector<HTMLElement>("#onehall-identity-bar")!
  const status = bar.querySelector('[role="status"]')!
  const mutations: MutationRecord[] = []
  const observer = new MutationObserver((records) => mutations.push(...records))
  observer.observe(bar, {
    attributes: true, attributeFilter: ["data-warning"], childList: true, subtree: true,
  })
  try {
    await vi.advanceTimersByTimeAsync(60_000)
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(mutations).toHaveLength(0)

    online = false
    await vi.advanceTimersByTimeAsync(30_000)
    expect(status.textContent).toBe("入口离线")
    expect(bar.dataset.warning).toBe("true")
    expect(mutations.map(({ type }) => type).sort()).toEqual(["attributes", "childList"])

    await vi.advanceTimersByTimeAsync(30_000)
    expect(fetch).toHaveBeenCalledTimes(4)
    expect(mutations).toHaveLength(2)
  } finally {
    observer.disconnect()
    window.dispatchEvent(new Event("pagehide"))
    vi.useRealTimers()
  }
})

it("keeps the identity active when the browser restores a page from its back-forward cache", async () => {
  boot()
  window.dispatchEvent(new PageTransitionEvent("pagehide", { persisted: true }))
  window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }))
  document.title = "Restored - Codeg"
  await vi.waitFor(() => expect(document.title).toBe("01 IntelMac · Restored - Codeg"))
})

it.each([["00", "#991b1b"], ["01", "#27272a"], ["02", "#166534"], ["03", "#1e40af"]])("uses the assigned color for hall %s in the bar and tab icon", (number, color) => {
  boot({ ...identity, number })
  const bar = document.querySelector<HTMLElement>("#onehall-identity-bar")!
  expect(bar.style.getPropertyValue("--onehall-color").toLowerCase()).toBe(color)
  const icon = document.querySelector<HTMLLinkElement>("#onehall-identity-icon")!
  expect(decodeURIComponent(icon.href).toLowerCase()).toContain(color)
})
