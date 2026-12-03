export const title = "Giving away the slot on a same-boot wake can overlap two builds";

const active = ({work}) => work === "leader running" || work === "descendants running";

export const state = ({power, ledger, execution}) => {
  const held = ledger.settlement.method === "held";
  if (power === "asleep") return ledger.slot === "A" ? "Mac asleep, A holds the slot" : "Mac asleep";
  if (ledger.b === "running") return active(execution) ? "A and B are running together" : "B running after A settled";
  if (ledger.b === "granted") return held ? "B holds the slot while A can still run" : "B has the grant after A settled";
  if (ledger.slot === "free") return held ? "Mac awake, A is running with no slot" : "A settled, slot free";
  if (execution.starts === 0) return "A holds the slot, B is queued";
  return active(execution) ? "A is running, B is queued" : "A is waiting for settlement, B is queued";
};

export const step = (action, before, after) => {
  if (action === "Suspend") return "Mac sleeps";
  if (action === "FullWake") {
    return before.ledger.slot === "A" && after.ledger.slot === "free"
      ? "Same-boot wake wrongly frees A's slot" : "Mac fully wakes on the same boot";
  }
  if (before.ledger.b !== after.ledger.b) {
    if (after.ledger.b === "running") return active(after.execution) ? "Start B before A has stopped" : "Start B";
    return after.ledger.settlement.method === "held" ? "Grant B without A's receipt" : "Grant B after settlement";
  }
  if (after.execution.starts > before.execution.starts) return "Start A";
  return action;
};
