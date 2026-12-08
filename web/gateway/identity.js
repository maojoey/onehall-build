/* Loaded only on HTML documents passing through OneHall's Codeg gateway. */
(() => {
  if (document.getElementById("onehall-identity-bar")) return
  const data = document.getElementById("onehall-identity-data")
  if (!data) return
  let identity
  try { identity = JSON.parse(data.textContent) } catch { return }
  if (!identity.hallId || !identity.name) return
  const label = [identity.number, identity.name].filter(Boolean).join(" ")
  // Stable across renames, reconnects and sorting; no machine addresses.
  let hash = 0
  for (const char of identity.hallId) hash = (hash * 31 + char.charCodeAt(0)) >>> 0
  // The gateway assigns these display numbers by stable hall ID.
  const hallColors = new Map([["00", "#991B1B"], ["01", "#27272A"], ["02", "#166534"], ["03", "#1E40AF"]])
  const color = hallColors.get(identity.number) ?? ["#1e40af", "#065f46", "#6b21a8", "#9a3412", "#9f1239", "#155e75"][hash % 6]
  const prefix = `${label} · `
  let observer, timer, sizeObserver, stopped = false, checking = false

  const boot = () => {
    if (stopped || document.getElementById("onehall-identity-bar")) return
    const bar = document.createElement("div")
    bar.id = "onehall-identity-bar"
    bar.setAttribute("role", "region")
    bar.setAttribute("aria-label", "当前机器")
    bar.style.setProperty("--onehall-color", color)
    if (hallColors.has(identity.number)) {
      document.documentElement.style.setProperty("--onehall-machine-accent", color)
    }
    if (identity.number === "01") bar.style.borderBottom = "1px solid #a1a1aa"
    const name = document.createElement("strong")
    name.textContent = `当前操作：${label}`
    name.title = `当前操作：${label}`
    const state = document.createElement("span")
    state.setAttribute("role", "status")
    const isolation = document.createElement("span")
    isolation.className = "onehall-isolation"
    isolation.textContent = identity.isolated ? "独立机器入口" : "同址切换：请勿多堂并开"
    const back = document.createElement("a")
    // Only the gateway supplies this URL; reject arbitrary protocols anyway.
    try {
      const url = new URL(identity.managementUrl, window.location.href)
      back.href = ["http:", "https:"].includes(url.protocol) ? url.href : "/_hall/"
    } catch { back.href = "/_hall/" }
    back.textContent = "返回总堂"
    bar.append(name, state, isolation, back)
    document.body.prepend(bar)
    document.documentElement.setAttribute("data-onehall-identity", "")

    const fixTitle = () => {
      if (!document.title.startsWith(prefix)) document.title = prefix + (document.title || "Codeg")
    }
    fixTitle()
    observer = new window.MutationObserver(fixTitle)
    observer.observe(document.head, { subtree: true, childList: true, characterData: true })

    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg")
    svg.setAttribute("viewBox", "0 0 32 32")
    const rect = document.createElementNS(svg.namespaceURI, "rect")
    rect.setAttribute("width", "32")
    rect.setAttribute("height", "32")
    rect.setAttribute("rx", "7")
    rect.setAttribute("fill", color)
    const text = document.createElementNS(svg.namespaceURI, "text")
    text.setAttribute("x", "16")
    text.setAttribute("y", "22")
    text.setAttribute("text-anchor", "middle")
    text.setAttribute("font-family", "system-ui,sans-serif")
    text.setAttribute("font-weight", "700")
    text.setAttribute("font-size", "17")
    text.setAttribute("fill", "white")
    text.textContent = identity.number || "堂"
    svg.append(rect, text)
    const icon = document.createElement("link")
    icon.id = "onehall-identity-icon"
    icon.rel = "icon"
    icon.type = "image/svg+xml"
    icon.href = "data:image/svg+xml," + encodeURIComponent(new window.XMLSerializer().serializeToString(svg))
    document.head.append(icon)

    const setState = (message, mismatch = false) => {
      if (state.textContent !== message) state.textContent = message
      const warning = String(mismatch || message !== "入口在线")
      if (bar.dataset.warning !== warning) bar.dataset.warning = warning
      let shield = document.getElementById("onehall-identity-shield")
      if (mismatch && !shield) {
        shield = document.createElement("div")
        shield.id = "onehall-identity-shield"
        shield.setAttribute("role", "alert")
        shield.textContent = "机器身份不一致，已遮挡此页。请返回总堂，使用各机器的独立入口重新打开。"
        document.body.append(shield)
        if (document.activeElement instanceof window.HTMLElement) document.activeElement.blur()
      } else if (!mismatch) shield?.remove()
    }
    setState(identity.online ? "入口在线" : "入口离线")
    const check = async () => {
      if (stopped || checking) return
      checking = true
      try {
        const res = await window.fetch("/_hall/gateway/identity", { credentials: "same-origin", cache: "no-store" })
        if (!res.ok) throw new Error("identity unavailable")
        const actual = await res.json()
        if (stopped) return
        if (actual.hallId !== identity.hallId) setState("机器身份不一致", true)
        else setState(actual.online ? "入口在线" : "入口离线")
      } catch {
        if (!stopped) {
          // Never remove an existing mismatch shield because a later fetch failed.
          if (!document.getElementById("onehall-identity-shield")) setState("连接未核实")
        }
      } finally { checking = false }
    }
    const blockWrongPage = (event) => {
      if (document.getElementById("onehall-identity-shield") && !bar.contains(event.target)) {
        event.preventDefault()
        event.stopImmediatePropagation()
      }
    }
    for (const event of ["click", "keydown", "submit", "beforeinput"]) document.addEventListener(event, blockWrongPage, true)
    window.addEventListener("focus", check)
    timer = window.setInterval(check, 30_000)
    if (window.ResizeObserver) {
      sizeObserver = new window.ResizeObserver(() => {
        document.documentElement.style.setProperty("--onehall-bar-height", `${bar.getBoundingClientRect().height}px`)
      })
      sizeObserver.observe(bar)
    }
    const onHide = (event) => {
      // A cached page resumes with the same document and existing bar.
      if (event.persisted) return
      stopped = true
      observer?.disconnect()
      sizeObserver?.disconnect()
      window.clearInterval(timer)
      window.removeEventListener("focus", check)
      window.removeEventListener("pageshow", check)
      window.removeEventListener("pagehide", onHide)
      for (const event of ["click", "keydown", "submit", "beforeinput"]) document.removeEventListener(event, blockWrongPage, true)
      document.documentElement.removeAttribute("data-onehall-identity")
      document.documentElement.style.removeProperty("--onehall-bar-height")
    }
    window.addEventListener("pageshow", check)
    window.addEventListener("pagehide", onHide)
  }
  if (document.body) boot()
  else document.addEventListener("DOMContentLoaded", boot, { once: true })
})()
