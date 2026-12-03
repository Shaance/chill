export const title = "One build request across a lost acknowledgement";
export const state = v => {
 if (v.launches > 1) return "Same build launched twice";
 if (v.stage === "sent") return v.launches > 0 ? "Caller retries after launch" : "Build requested";
 return {permitted:"Durable grant recorded", awaitingAck:"Build launched", confirmed:"Launch confirmed",unknown:"Outcome unknown, inspect",disconnected:v.launches ? "Contact lost after launch" : "Contact lost before launch"}[v.stage];
};
export const step = name => ({Reserve:"Record grant", Spawn:"Launch", Acknowledge:"Confirm", LoseContact:"Lose contact", Resubmit:"Retry", Recover:"Find spent grant",Done:"Wait"})[name] ?? name;
