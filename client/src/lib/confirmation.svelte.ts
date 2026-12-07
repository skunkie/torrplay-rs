// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

export const confirmation = $state<{
  prompt: { title: string; confirm: string; resolve: (accepted: boolean) => void } | undefined;
}>({ prompt: undefined });

export function requestConfirmation(title: string, confirm: string): Promise<boolean> {
  if (confirmation.prompt) return Promise.resolve(false);
  return new Promise((resolve) => {
    confirmation.prompt = { title, confirm, resolve };
  });
}

export function finishConfirmation(accepted: boolean): void {
  const prompt = confirmation.prompt;
  confirmation.prompt = undefined;
  prompt?.resolve(accepted);
}
