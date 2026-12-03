export const title = "Two build requests share one slot";

export const state = v => {
  if (v.aExecution === "Running" && v.bExecution === "Running") return "Both builds running";
  if (v.bExecution === "Exited") return "B finished";
  if (v.bExecution === "Running") return "B running";
  if (v.slot === "B") {
    if (v.aExecution === "Running") return "B has the grant while A runs";
    return v.aStatus === "Resolved" ? "B has the grant" : "B has the grant while A is unresolved";
  }
  if (v.aStatus === "Resolved") return "A resolved, slot free";
  if (v.aStatus === "Queued") return "Both requests queued";
  if (v.slot === "Free") return "A unresolved, slot empty";
  if (v.aEvidence) return "Owner evidence available";
  if (v.aExecution === "Exited") return "A exited, evidence pending";
  if (v.aExecution === "Fenced") return "A cannot launch, evidence pending";
  if (v.aExecution === "Running") {
    return v.schedulerUp ? "A running, slot held" : "A running, scheduler down";
  }
  return "A has the grant";
};

const labels = {
  DurablyGrantA: "Record A's grant",
  DurablyGrantB: "Record B's grant",
  SpawnA: "Start A",
  SpawnB: "Start B",
  ProcessExitA: "A exits",
  ProcessExitB: "B exits",
  FenceUnspawnedA: "Owner closes A's launch path",
  OwnerProvidesEvidenceA: "Owner supplies evidence",
  ReconcileA: "Record evidence and free the slot",
  DisconnectA: "A's caller disconnects",
  ReconnectA: "A's caller reconnects",
  CrashScheduler: "Scheduler crashes",
  RestartScheduler: "Scheduler restarts",
  ChangeEligibilityB: "B's eligibility changes",
};

export const step = action => labels[action] ?? action;
