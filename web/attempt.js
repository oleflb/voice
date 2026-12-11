// Route an incoming update before touching the DOM or the peer connection.
export function routeAttempt(p, update, now, began) {
  let attempt = update.Signal?.attempt ?? 0;
  if (attempt) update = { Signal: update.Signal.signal };
  const retry = p && now >= (p.retryAt ?? 0);
  if (p && update.Signal && attempt < p.attempt) return;
  if (p && attempt > p.attempt && update.Signal?.Remove) {
    if (p.nextIce?.attempt === attempt) p.nextIce.candidates.delete(update.Signal.Remove);
    return;
  }
  if (p && attempt > p.attempt && update.Signal?.Ice) {
    if (p.nextIce?.attempt !== attempt) p.nextIce = { attempt, candidates: new Set() };
    if (p.nextIce.candidates.size < 32) p.nextIce.candidates.add(update.Signal.Ice);
    return;
  }
  if (p?.ended && update.Presence && !update.Presence.dial && retry) {
    p.retryAt = now + 8000;
    return { reconnect: true };
  }
  if (p && ((update.Signal === "Reconnect" && attempt === p.attempt && retry)
      || (p.ended && update.Presence?.dial && retry))) {
    attempt = Math.max(p.attempt + 1, Math.floor((now - began) / 1000));
    update = { Presence: { dial: true } };
  }
  if (p && attempt > p.attempt && (update.Signal?.Offer || update.Presence?.dial)) {
    return { attempt, update, candidates: p.nextIce?.attempt === attempt ? p.nextIce.candidates : new Set() };
  }
  if (p && update.Signal && attempt !== p.attempt) return;
  return { attempt, update };
}
