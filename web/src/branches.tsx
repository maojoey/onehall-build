import { useState } from "react"
import { call, type Hall } from "./api"
import { Act, Badge, Card, Empty, Err, Field, Page, Table, useLoad } from "./ui"

type Peer = { hallId: string; name: string; enabled: boolean }
type Link = { hqUrl?: string; hallId?: string } | null
type Identity = { name: string; role: string } | null

// On the head hall: who may connect. On a branch: where its head hall is.
export function Branches({ hall }: { hall: Hall }) {
  const id = useLoad(() => call<Identity>(hall, "cross", "identity"), [hall])
  const peers = useLoad(() => call<Peer[]>(hall, "cross", "peers"), [hall])
  const link = useLoad(() => call<Link>(hall, "cross", "link"), [hall])
  const [name, setName] = useState("")
  const [addr, setAddr] = useState(window.location.origin)
  const [tier, setTier] = useState("all")
  const [code, setCode] = useState<{ name: string; code: string } | null>(null)
  const [joinCode, setJoinCode] = useState("")
  const [joined, setJoined] = useState<string | null>(null)
  const invite = async (n: string) => {
    const r = await call<{ code: string }>(hall, "cross", "invite", { name: n, url: addr, tier })
    setCode({ name: n, code: r.code })
  }
  const [edit, setEdit] = useState<Record<string, string>>({})
  const [l, setL] = useState({ hqUrl: "", hallId: "", secret: "" })
  const [me, setMe] = useState({ name: "", role: "branch" })
  return (
    <Page title="分堂" desc="总堂在这里添加分堂并给出加入码；分堂贴上加入码就连上总堂。">
      <Card title="这一堂">
        <Err text={id.error} />
        <p>
          {id.data ? (
            <>
              <strong>{id.data.name}</strong>{" "}
              <Badge tone="info">{id.data.role === "hq" ? "总堂" : "分堂"}</Badge>
            </>
          ) : (
            <span className="muted">还没有设置名字</span>
          )}
        </p>
        <div className="form">
          <Field label="名字">
            <input value={me.name} onChange={(e) => setMe({ ...me, name: e.target.value })} />
          </Field>
          <Field label="类型">
            <select value={me.role} onChange={(e) => setMe({ ...me, role: e.target.value })}>
              <option value="hq">总堂</option>
              <option value="branch">分堂</option>
            </select>
          </Field>
        </div>
        <div className="form-actions">
          <Act primary label="设置" disabled={!me.name} run={() => call(hall, "cross", "set_identity", me)} done={id.reload} />
        </div>
      </Card>
      <Card title="分堂" desc="在总堂上登记。" flush>
        <Err text={peers.error} />
        {peers.data?.length === 0 ? (
          <Empty text="还没有登记分堂。" />
        ) : (
          peers.data && (
            <Table head={["名字", "状态", "改名", ""]}>
              {peers.data.map((p) => (
                <tr key={p.hallId}>
                  <td>
                    <strong>{p.name}</strong>
                  </td>
                  <td>
                    <Badge tone={p.enabled ? "ok" : "neutral"}>{p.enabled ? "启用" : "已停用"}</Badge>
                  </td>
                  <td style={{ minWidth: 200 }}>
                    <div className="row" style={{ flexWrap: "nowrap" }}>
                      <input
                        style={{ height: 28 }}
                        placeholder="新名字"
                        value={edit[p.hallId] ?? ""}
                        onChange={(e) => setEdit({ ...edit, [p.hallId]: e.target.value })}
                      />
                      <Act
                        small
                        label="改名"
                        disabled={!edit[p.hallId]}
                        run={() => call(hall, "cross", "rename_peer", { hallId: p.hallId, name: edit[p.hallId] })}
                        done={peers.reload}
                      />
                    </div>
                  </td>
                  <td className="actions">
                    <Act small label="重新生成加入码" run={() => invite(p.name)} done={peers.reload} />
                    <Act
                      small
                      danger
                      label="移除"
                      run={async () => {
                        if (!window.confirm(`移除分堂 ${p.name}？它连不上来，授权也会收回。`)) return
                        await call(hall, "cross", "remove_peer", { hallId: p.hallId })
                      }}
                      done={peers.reload}
                    />
                    <Act
                      small
                      label={p.enabled ? "停用" : "启用"}
                      run={() => call(hall, "cross", "set_peer_enabled", { hallId: p.hallId, enabled: !p.enabled })}
                      done={peers.reload}
                    />
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
        <div className="card-body" style={{ borderTop: "1px solid var(--border)", marginTop: 0 }}>
          <div className="form">
            <Field label="新分堂的名字">
              <input placeholder="例如 mac" value={name} onChange={(e) => setName(e.target.value)} />
            </Field>
            <Field label="分堂连总堂用的地址" hint="分堂的电脑要能打开这个地址" full>
              <input value={addr} onChange={(e) => setAddr(e.target.value)} />
            </Field>
            <Field label="分堂可以派活过来的权限">
              <select value={tier} onChange={(e) => setTier(e.target.value)}>
                <option value="all">全部</option>
                <option value="workspace">工作区（仅 Codex）</option>
              </select>
            </Field>
          </div>
          <div className="form-actions">
            <Act
              primary
              label="添加分堂"
              disabled={!name || !addr}
              run={() => invite(name)}
              done={() => {
                setName("")
                peers.reload()
              }}
            />
          </div>
          {code && (
            <div className="stack" style={{ gap: 8 }}>
              <p className="notice">加入码只显示这一次。在分堂上运行 onehall join，或把它贴到分堂网页的“加入总堂”里。分堂 {code.name}：</p>
              <textarea readOnly rows={4} value={code.code} onFocus={(e) => e.currentTarget.select()} />
              <div className="row">
                <button onClick={() => navigator.clipboard?.writeText(code.code)}>复制</button>
                <button onClick={() => setCode(null)}>已抄好</button>
              </div>
            </div>
          )}
        </div>
      </Card>
      <Card title="加入总堂" desc="在分堂上做：贴上总堂给的加入码。">
        <div className="form">
          <Field label="加入码" full>
            <textarea rows={3} placeholder="oh1...." value={joinCode} onChange={(e) => setJoinCode(e.target.value)} />
          </Field>
        </div>
        <div className="form-actions">
          <Act
            primary
            label="加入"
            disabled={!joinCode.trim()}
            run={async () => {
              const r = await call<{ hq: string; name: string }>(hall, "cross", "join", { code: joinCode })
              setJoined(`已加入总堂 ${r.hq}，本堂名字 ${r.name}。`)
            }}
            done={() => {
              setJoinCode("")
              link.reload()
              id.reload()
            }}
          />
        </div>
        {joined && <p className="notice">{joined}</p>}
      </Card>
      <Card title="连到总堂（手动）" desc="不用加入码时，自己填总堂给的编号和密钥。">
        <Err text={link.error} />
        <p className="sub">
          当前：{link.data?.hqUrl ? `${link.data.hqUrl}（编号 ${link.data.hallId}）` : "未设置"}
        </p>
        <div className="form">
          <Field label="总堂地址" full>
            <input placeholder="wss://hq.example/relay/ws" value={l.hqUrl} onChange={(e) => setL({ ...l, hqUrl: e.target.value })} />
          </Field>
          <Field label="本堂编号">
            <input value={l.hallId} onChange={(e) => setL({ ...l, hallId: e.target.value })} />
          </Field>
          <Field label="密钥">
            <input type="password" value={l.secret} onChange={(e) => setL({ ...l, secret: e.target.value })} />
          </Field>
        </div>
        <div className="form-actions">
          <Act
            primary
            label="保存"
            disabled={!l.hqUrl || !l.hallId || !l.secret}
            run={() => call(hall, "cross", "set_link", l)}
            done={() => {
              setL({ hqUrl: "", hallId: "", secret: "" })
              link.reload()
            }}
          />
        </div>
      </Card>
    </Page>
  )
}
