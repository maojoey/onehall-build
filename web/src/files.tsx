import { Download } from "lucide-react"
import { downloadUrl, type Hall } from "./api"
import { sizeLabel } from "./attach"

export type FileRef = { name: string; size: number; xferId?: string }

/** The file list a row carries as a JSON string (`files`, `resultFiles`). */
export function parseFiles(json: string | null | undefined): FileRef[] {
  if (!json) return []
  try {
    const v = JSON.parse(json) as FileRef[]
    return Array.isArray(v) ? v : []
  } catch {
    return []
  }
}

/** Download links for files this hall holds (those with a transfer id). */
export function FileLinks({ hall, json, label }: { hall: Hall; json: string | null | undefined; label?: string }) {
  const files = parseFiles(json).filter((f) => f.xferId)
  if (files.length === 0) return null
  return (
    <div className="files-list">
      {label && <span className="sub">{label}</span>}
      {files.map((f) => (
        <a key={f.xferId} className="dl" href={downloadUrl(hall, f.xferId!)} download={f.name}>
          <Download size={13} /> {f.name}（{sizeLabel(f.size)}）
        </a>
      ))}
    </div>
  )
}
