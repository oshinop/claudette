import { describe, expect, test } from "bun:test";
import { appendFileSync, existsSync } from "node:fs";
import { homedir } from "node:os";
import { basename, join } from "node:path";
import { onRemote, project, projectKey, resultText, scenario, start, until } from "./harness";

const MOCK = process.env.MOCK_API ?? "http://mockapi:8080";

const cutTheLink = () => Bun.spawnSync(["pkill", "-f", "__helper connect"]);
const holdersOnRemote = () => onRemote("pgrep -f '__helper [h]old' | wc -l");
const runFilesOnRemote = () => onRemote("ls /tmp | grep -c '^claudette-' || true");
const sshfsOnRemote = () => onRemote("pgrep -x sshfs | wc -l");
const mountsOnRemote = () => onRemote("mount -t fuse.sshfs | wc -l");
const workspaceMountsOnRemote = () => onRemote(`mount -t fuse.sshfs | grep -c " on $HOME/.claudette/ws/" || true`);
const longTurn = async (seconds: number) => scenario([{ tool: "Bash", input: { command: `sleep ${seconds}` } }, { text: "done" }]);

describe("the session helper", () => {
  test("the binary is copied once and cached on the remote machine, and nothing of a run stays behind", async () => {
    const dir = project();
    for (const n of [1, 2]) {
      const run = Bun.spawnSync(["claudette", "-p", `run ${n}`], { cwd: dir, stdin: "ignore", stdout: "pipe", stderr: "pipe" });
      expect(run.exitCode, run.stderr.toString()).toBe(0);
    }
    expect(onRemote("ls ~/.claudette/bin | wc -l")).toBe("1");
    expect(onRemote("ls ~/.claudette/bin/*/claudette | wc -l")).toBe("1");
    expect(await until(() => holdersOnRemote() === "0" && runFilesOnRemote() === "0", 5_000)).toBe(true);
  });

  test("a run that copies the binary first still carries a resumed transcript larger than ssh takes in before the helper answers", async () => {
    const dir = project();
    const id = await scenario([{ text: "turn-done" }]);
    const run = (args: string[]) => Bun.spawnSync(["claudette", "-p", ...args, "--output-format", "json"], { cwd: dir, stdin: "ignore", stdout: "pipe", stderr: "pipe" });
    const first = run([`[[scenario:${id}]] the codeword is medlar`]);
    expect(first.exitCode, first.stderr.toString()).toBe(0);
    const session: unknown = JSON.parse(first.stdout.toString()).session_id;
    expect(typeof session).toBe("string");
    const summary = `${JSON.stringify({ type: "summary", summary: "x".repeat(1000), leafUuid: "none" })}\n`;
    appendFileSync(join(homedir(), ".claude", "projects", projectKey(dir), `${session}.jsonl`), summary.repeat(3000));
    onRemote("rm -rf ~/.claudette/bin");
    const resumed = run(["--resume", String(session), `[[scenario:${id}]] what was it?`]);
    expect(resumed.exitCode, resumed.stderr.toString()).toBe(0);
    expect(JSON.parse(resumed.stdout.toString()).result).toBe("turn-done");
    expect(onRemote("ls ~/.claudette/bin/*/claudette | wc -l")).toBe("1");
  });

  test("a dropped connection does not end a host session: the tool call in flight finishes and the reply arrives", async () => {
    const dir = project();
    const id = await scenario([{ tool: "Bash", input: { command: "sleep 4; echo after-the-drop" } }, { text: "reply: {{last_tool_result}}" }]);
    const session = start(dir, { allowedTools: ["Bash"] });
    const turn = session.turn(`[[scenario:${id}]] wait it out`);
    await Bun.sleep(1500);
    expect(cutTheLink().exitCode).toBe(0);
    const result = await turn;
    await session.close();
    expect(resultText(result)).toBe("reply: after-the-drop");
  });

  test("a -p run survives this machine going quiet: stopped, its link cut, then back", async () => {
    const dir = project();
    const id = await scenario([{ tool: "Bash", input: { command: "touch started && sleep 2 && echo before" } }, { tool: "Bash", input: { command: "echo after" } }, { text: "{{last_tool_result}}" }]);
    const proc = Bun.spawn(["claudette", "-p", `[[scenario:${id}]] go`, "--output-format", "json", "--allowedTools", "Bash"], { cwd: dir, stdout: "pipe", stderr: "pipe" });
    expect(await until(() => existsSync(join(dir, "started")))).toBe(true);
    process.kill(proc.pid, "SIGSTOP");
    cutTheLink();
    await Bun.sleep(3000);
    process.kill(proc.pid, "SIGCONT");
    expect(await proc.exited).toBe(0);
    expect((JSON.parse(await new Response(proc.stdout).text()) as { result: string }).result).toBe("after");
  });

  test("a session whose local machine never returns ends on the remote machine after the detach timeout, and cleans up", async () => {
    const dir = project();
    const id = await scenario([{ tool: "Bash", input: { command: "sleep 60" } }, { text: "done" }]);
    const proc = Bun.spawn(["claudette", "-p", `[[scenario:${id}]] go`, "--allowedTools", "Bash"], { cwd: dir, env: { ...process.env, CLAUDETTE_DETACH_TIMEOUT: "3s" }, stdout: "ignore", stderr: "ignore" });
    expect(await until(() => holdersOnRemote() === "1", 20_000)).toBe(true);
    proc.kill("SIGKILL");
    cutTheLink();
    expect(await until(() => holdersOnRemote() === "0" && runFilesOnRemote() === "0", 20_000)).toBe(true);
  });

  test("a session whose shell on the remote machine is killed leaves no sshfs, mount or run file there", async () => {
    const dir = project();
    const id = await longTurn(60);
    const proc = Bun.spawn(["claudette", "-p", `[[scenario:${id}]] go`, "--allowedTools", "Bash"], { cwd: dir, stdout: "ignore", stderr: "ignore" });
    expect(await until(() => holdersOnRemote() === "1" && mountsOnRemote() !== "0", 20_000)).toBe(true);
    onRemote(`kill -9 $(pgrep -P "$(pgrep -f '__helper [h]old')")`);
    expect(await proc.exited).not.toBe(0);
    expect(await until(() => sshfsOnRemote() === "0" && mountsOnRemote() === "0" && holdersOnRemote() === "0" && runFilesOnRemote() === "0", 20_000)).toBe(true);
  });

  test("when a mount's sshfs dies during a session, the mount goes within seconds and the session says so", async () => {
    const dir = project();
    const id = await longTurn(8);
    const proc = Bun.spawn(["claudette", "-p", `[[scenario:${id}]] go`, "--allowedTools", "Bash"], { cwd: dir, stdout: "ignore", stderr: "pipe" });
    expect(await until(() => workspaceMountsOnRemote() === "1", 20_000)).toBe(true);
    onRemote(`pkill -9 -f "^sshfs .* :/ $HOME/[.]claudette/ws/"`);
    expect(await until(() => workspaceMountsOnRemote() === "0", 5_000)).toBe(true);
    await proc.exited;
    expect(await new Response(proc.stderr).text()).toContain("a mount of this machine ended on the remote machine");
    expect(await until(() => sshfsOnRemote() === "0" && mountsOnRemote() === "0", 20_000)).toBe(true);
  });

  test("a new session stops what earlier claudette sessions left running on the remote machine, and nothing else", async () => {
    const left = (args: string) => onRemote(`setsid bash -c 'exec -a sshfs sh -c "sleep 600; :" ${args}' </dev/null >/dev/null 2>&1 &`);
    left(`-f -o passive,uid=1000 :/ $HOME/.claudette/ws/0123456789ab/gone-01234567`);
    left(`-f -o reconnect remote@elsewhere:/data $HOME/work/client`);
    const running = (path: string) => onRemote(`pgrep -f '^sshfs .*${path}' | wc -l`);
    expect(await until(() => running("[.]claudette/ws/0123456789ab/gone") === "1" && running("work/client") === "1")).toBe(true);
    await Bun.sleep(61_000);
    const run = Bun.spawnSync(["claudette", "-p", "hi"], { cwd: project(), stdin: "ignore", stdout: "pipe", stderr: "pipe" });
    expect(run.exitCode, run.stderr.toString()).toBe(0);
    expect(await until(() => running("[.]claudette/ws/0123456789ab/gone") === "0", 5_000)).toBe(true);
    expect(running("work/client")).toBe("1");
    onRemote("pkill -f '^sshfs .*work/client'");
  });

  test("a message reaches a session that skips permission prompts, as from its own child", async () => {
    const target = project();
    const readyId = await scenario([{ text: "ready" }]);
    const a = start(target, { permissionMode: "bypassPermissions", allowDangerouslySkipPermissions: true } as never);
    await a.turn(`[[scenario:${readyId}]] stand by`);
    try {
      const marker = `BYPASS-${Math.random().toString(36).slice(2)}`;
      const id = await scenario([{ tool: "SendMessage", input: { to: basename(target), message: marker } }, { text: "{{last_tool_result}}" }]);
      const run = Bun.spawnSync(["claudette", "-p", `[[scenario:${id}]] tell`, "--output-format", "json"], { cwd: project(), stdout: "pipe", stderr: "pipe" });
      expect(run.exitCode, run.stderr.toString()).toBe(0);
      let delivered = false;
      for (let i = 0; i < 100 && !delivered; i++) {
        const all = (await (await fetch(`${MOCK}/_log`)).json()) as { messages: unknown[] }[];
        delivered = all.some((r) => JSON.stringify(r.messages).includes(marker) && JSON.stringify(r.messages).includes("Another Claude session"));
        if (!delivered) await Bun.sleep(200);
      }
      expect(delivered).toBe(true);
    } finally {
      await a.close();
    }
  });

  const twoCalls = async (dir: string, text = "result={{last_tool_result}} error={{last_tool_error}}") => {
    const id = await scenario([
      { tool: "Bash", input: { command: "sleep 6; echo first", description: "wait" } },
      { tool: "Bash", input: { command: "touch second-ran && echo second", description: "again" } },
      { text },
    ]);
    const run = Bun.spawn(["claudette", "-p", `[[scenario:${id}]] go`, "--output-format", "json", "--allowedTools", "Bash"], { cwd: dir, stdin: "ignore", stdout: "pipe", stderr: "pipe" });
    expect(await until(() => holdersOnRemote() === "1", 15_000)).toBe(true);
    await Bun.sleep(1_500);
    return async () => {
      expect(await run.exited).toBe(0);
      return String(JSON.parse(await new Response(run.stdout).text()).result);
    };
  };

  test("another version's upload keeps the build a running session uses, and removes it once the session has ended", async () => {
    const dir = project();
    const done = await twoCalls(dir);
    const build = onRemote("ls ~/.claudette/bin");
    onRemote(
      `cd ~/.claudette/bin && mkdir old newer1 newer2 && cp ${build}/claudette old/ && touch -d 2020-01-01 old/claudette && sleep 1 && cp ${build}/claudette newer1/ && cp ${build}/claudette newer2/ && touch newer1/claudette newer2/claudette && newer2/claudette __helper prune`,
    );
    expect(onRemote("ls ~/.claudette/bin").split("\n").sort()).toEqual([build, "newer1", "newer2"].sort());
    expect(await done()).toBe("result=second error=false");
    expect(await until(() => holdersOnRemote() === "0", 5_000)).toBe(true);
    onRemote("~/.claudette/bin/newer2/claudette __helper prune");
    expect(onRemote("ls ~/.claudette/bin").split("\n").sort()).toEqual(["newer1", "newer2"]);
    onRemote("rm -rf ~/.claudette/bin");
  });

  test("with its build gone all the same, the permission hook refuses every call", async () => {
    const dir = project();
    const done = await twoCalls(dir, "error={{last_tool_error}}");
    onRemote("rm -rf ~/.claudette/bin");
    expect(await done()).toBe("error=true");
    expect(existsSync(join(dir, "second-ran"))).toBe(false);
  });
});
