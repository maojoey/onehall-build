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
  const [secret, setSecret] = useState<{ name: string; hallId: string; secret: string } | null>(null)
  const [edit, setEdit] = useState<Record<string, string>>({})
  const [l, setL] = useState({ hqUrl: "", hallId: "", secret: "" })
  const [me, setMe] = useState({ name: "", role: "branch" })
  return (
    <Page title="分堂" desc="总堂登记哪些分堂可以连上来；分堂在这里设置总堂的地址。">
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
              <input value={name} onChange={(e) => setName(e.target.value)} />
            </Field>
          </div>
          <div className="form-actions">
            <Act
              primary
              label="登记分堂"
              disabled={!name}
              run={async () => {
                const r = await call<{ hallId: string; secret: string }>(hall, "cross", "register_peer", { name })
                setSecret({ name, ...r })
              }}
              done={() => {
                setName("")
                peers.reload()
              }}
            />
          </div>
          {secret && (
            <div className="stack" style={{ gap: 8 }}>
              <p className="notice">只显示这一次，请马上抄到分堂上。分堂 {secret.name}：</p>
              <pre>{`编号 ${secret.hallId}\n密钥 ${secret.secret}`}</pre>
              <div>
                <button onClick={() => setSecret(null)}>已抄好</button>
              </div>
            </div>
          )}
        </div>
      </Card>
      <Card title="连到总堂" desc="在分堂上设置。">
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
