// "s1" was forked from "s0" and owns a running subagent ("Ada") and a finished one ("Bo"). A prompt to "s1" finishes
// Ada and starts Bo again, as a parent's `new_task` mail would, while neither subagent is open here and "s1" stays idle.
import { mountSession } from "./sessionFixture";

mountSession((agent) => {
  agent.sessions[0] = { ...agent.sessions[0]!, meta: { parentSessionId: "s0" } };
  agent.running.add("c1");
  // The parent itself never reports running here, so only the host's runtime changes can update the rows.
  agent.onPrompt = (call) => {
    agent.setRunning("c1", false);
    agent.setRunning("c2", true);
    agent.respond(call.id, { stopReason: "end_turn" });
  };
  agent.replays.set("s1", [agent.userMessage("s1", "u", "Split the parser"), agent.agentMessage("s1", "a", "Started two helpers.")]);
}, undefined, [
  { sessionId: "s0", cwd: "/work/alpha", title: "Original plan" },
  { sessionId: "c1", cwd: "/work/alpha", title: "Lexer", modifiedAtMs: "2", meta: { ownership: { sessionId: "s1", name: "lexer", nickname: "Ada" } } },
  { sessionId: "c2", cwd: "/work/alpha", title: "Grammar", modifiedAtMs: "1", meta: { ownership: { sessionId: "s1", name: "grammar", nickname: "Bo" } } },
]);
