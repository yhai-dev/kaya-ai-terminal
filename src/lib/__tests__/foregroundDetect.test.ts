import { describe, it, expect } from "vitest";
import { detectForegroundProcess } from "../foregroundDetect";

describe("detectForegroundProcess (round-90c)", () => {
  // ─── Idle / default zsh prompt — foreground = false ─────────────

  it("returns false for literal 'zsh' (no process)", () => {
    expect(detectForegroundProcess("zsh")).toBe(false);
  });

  it("returns false for 'shell' (fallback label)", () => {
    expect(detectForegroundProcess("shell")).toBe(false);
  });

  it("returns false for empty string", () => {
    expect(detectForegroundProcess("")).toBe(false);
  });

  it("returns false for whitespace-only title", () => {
    expect(detectForegroundProcess("   ")).toBe(false);
  });

  it("returns false for macOS default zsh user@host title", () => {
    // The exact title from the user's bug report screenshot:
    // "lili@lilideMacBook-Pro-74". Without this, every fresh tab was
    // flagged as having a running process.
    expect(detectForegroundProcess("lili@lilideMacBook-Pro-74")).toBe(false);
  });

  it("returns false for simple user@host titles", () => {
    expect(detectForegroundProcess("user@host")).toBe(false);
    expect(detectForegroundProcess("root@server")).toBe(false);
  });

  it("returns false for zsh cwd-based prompt titles", () => {
    expect(detectForegroundProcess("~/projects/foo")).toBe(false);
    expect(detectForegroundProcess("/Users/me/work")).toBe(false);
    expect(detectForegroundProcess("/tmp")).toBe(false);
  });

  it("returns false for plain hostname titles (custom prompts)", () => {
    expect(detectForegroundProcess("my-mac.local")).toBe(false);
    expect(detectForegroundProcess("devbox.lan")).toBe(false);
  });

  // ─── Known foreground processes — foreground = true ──────────────

  it("returns true for vim / nvim / emacs / nano", () => {
    expect(detectForegroundProcess("vim")).toBe(true);
    expect(detectForegroundProcess("vim foo.txt")).toBe(true);
    expect(detectForegroundProcess("nvim")).toBe(true);
    expect(detectForegroundProcess("emacs")).toBe(true);
    expect(detectForegroundProcess("nano /etc/hosts")).toBe(true);
  });

  it("returns true for pagers (less / more / man)", () => {
    expect(detectForegroundProcess("less")).toBe(true);
    expect(detectForegroundProcess("less /var/log/syslog")).toBe(true);
    expect(detectForegroundProcess("man bash")).toBe(true);
  });

  it("returns true for REPLs (python / node / irb)", () => {
    expect(detectForegroundProcess("python")).toBe(true);
    expect(detectForegroundProcess("python3")).toBe(true);
    expect(detectForegroundProcess("ipython")).toBe(true);
    expect(detectForegroundProcess("node")).toBe(true);
    expect(detectForegroundProcess("irb")).toBe(true);
  });

  it("returns true for shells within shells (bash / fish / zsh)", () => {
    // Note: this matches "zsh" alone as foreground, but `detectForegroundProcess`
    // handles the literal "zsh" idle pattern BEFORE checking the denylist,
    // so the literal "zsh" returns false. The denylist only fires for
    // titles like "bash -i" or "zsh -l" that aren't the exact idle token.
    expect(detectForegroundProcess("bash")).toBe(true);
    expect(detectForegroundProcess("fish")).toBe(true);
  });

  it("returns true for networked tools (ssh / mossh / telnet)", () => {
    expect(detectForegroundProcess("ssh user@server")).toBe(true);
    expect(detectForegroundProcess("mosh server")).toBe(true);
  });

  it("returns true for multiplexers (tmux / screen)", () => {
    expect(detectForegroundProcess("tmux")).toBe(true);
    expect(detectForegroundProcess("tmux:0")).toBe(true);
    expect(detectForegroundProcess("screen")).toBe(true);
  });

  it("returns true for system monitors (top / htop / btop)", () => {
    expect(detectForegroundProcess("top")).toBe(true);
    expect(detectForegroundProcess("htop")).toBe(true);
    expect(detectForegroundProcess("btop")).toBe(true);
  });

  // ─── Trim handling ───────────────────────────────────────────────

  it("trims whitespace before classifying", () => {
    expect(detectForegroundProcess("  zsh  ")).toBe(false);
    expect(detectForegroundProcess("  vim  ")).toBe(true);
  });

  // ─── Conservative fallback ───────────────────────────────────────

  it("returns true for unknown titles (conservative fallback)", () => {
    // Documented behavior: unknown titles are treated as foreground so
    // the close-confirm uses the "running process" wording — a safe
    // over-prompt rather than missing a real foreground process.
    expect(detectForegroundProcess("some-unknown-process")).toBe(true);
  });
});