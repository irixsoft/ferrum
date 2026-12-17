import { useState } from "react";
import { KeyRound } from "lucide-react";
import { ApiError, useDisablePasswords } from "@/lib/api";
import type { Security } from "@/types/api";
import { Card, CardBody, CardHeader } from "@/components/ui/Card";
import { Button } from "@/components/ui/Button";
import { Badge } from "@/components/ui/Badge";
import { Code } from "@/components/ui/Code";
import { Sheet } from "@/components/ui/Sheet";

const message = (e: unknown) => (e instanceof ApiError ? e.message : e ? String(e) : null);

export function SshCard({ ssh, hostname }: { ssh: Security["ssh"]; hostname: string }) {
  const disable = useDisablePasswords();
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState("");
  const hasKeys = ssh.keys.length > 0;

  return (
    <Card className="h-full">
      <CardHeader
        title="SSH"
        hint={`Port ${ssh.port} · password login ${ssh.password_auth ? "allowed" : "disabled"}`}
        action={
          !ssh.password_auth ? (
            <Badge tone="ok">Keys only</Badge>
          ) : hasKeys ? (
            <Button size="sm" variant="primary" onClick={() => setOpen(true)}>
              Disable password login
            </Button>
          ) : null
        }
      />
      <CardBody className="pb-3">
        {hasKeys ? (
          <ul>
            {ssh.keys.map((k) => (
              <li key={k.fingerprint} className="flex items-start gap-2 py-2 border-b border-line last:border-0 min-w-0">
                <KeyRound size={13} className="text-ink-4 shrink-0 mt-[3px]" />
                <div className="min-w-0">
                  <p className="text-[12.5px] text-ink-2 truncate">
                    {k.comment} · {k.kind} {k.bits} · {k.accounts.join(", ")}
                  </p>
                  <p className="font-mono text-[12px] text-ink-4 truncate">{k.fingerprint}</p>
                </div>
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-[13px] text-ink-2 leading-relaxed">
            No SSH key is installed, so password login stays on: disabling it now would lock you
            out. Add your public key to <Code>/root/.ssh/authorized_keys</Code> and it will appear
            here.{" "}
            <a
              href="https://documentation.ubuntu.com/server/how-to/security/openssh-server/"
              target="_blank"
              rel="noreferrer"
              className="text-accent hover:underline"
            >
              How to add a key
            </a>
          </p>
        )}
        {disable.error && !open ? <p className="text-[12.5px] text-fail mt-3">{message(disable.error)}</p> : null}
      </CardBody>
      <Sheet
        open={open}
        onClose={() => setOpen(false)}
        title="Disable password login"
        side="center"
        footer={
          <div className="flex justify-end gap-2">
            <Button variant="ghost" onClick={() => setOpen(false)}>
              Cancel
            </Button>
            <Button
              variant="danger"
              disabled={typed !== hostname || disable.isPending}
              onClick={async () => {
                await disable.mutateAsync(typed);
                setOpen(false);
                setTyped("");
              }}
            >
              Disable
            </Button>
          </div>
        }
      >
        <p className="text-[13px] text-ink-2 leading-relaxed">
          From now on only the {ssh.keys.length === 1 ? "key" : `${ssh.keys.length} keys`} above can
          sign in. Make sure one of them is on the machine you are using. Type{" "}
          <strong className="text-ink">{hostname}</strong> to confirm.
        </p>
        <input
          autoFocus
          value={typed}
          onChange={(e) => setTyped(e.target.value)}
          placeholder={hostname}
          className="mt-3 w-full h-9 px-3 bg-inset border border-line-strong rounded-control text-sm text-ink placeholder:text-ink-4"
        />
        {disable.error ? <p className="text-[12.5px] text-fail mt-2">{message(disable.error)}</p> : null}
      </Sheet>
    </Card>
  );
}
