import { vi } from "vitest";

export const invokeMock = vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>(
  async () => undefined,
);
