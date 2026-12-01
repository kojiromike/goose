let quitConfirmed = false;

export function markQuitConfirmed(): void {
  quitConfirmed = true;
}

export function isQuitConfirmed(): boolean {
  return quitConfirmed;
}
