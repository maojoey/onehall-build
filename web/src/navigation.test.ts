import { codegReturn } from "./navigation"

it("resumes a Codeg session on the selected machine without accepting an external redirect", () => {
  expect(codegReturn("?returnTo=%2Fworkspace%3Fsession%3Dabc", "https://intel.example")).toBe("/workspace?session=abc")
  for (const path of ["https://evil.example/", "//evil.example/", "/\\evil.example/", "/_hall/", "/_hall/b/other/"]) {
    expect(codegReturn("?returnTo=" + encodeURIComponent(path), "https://intel.example")).toBeNull()
  }
})
