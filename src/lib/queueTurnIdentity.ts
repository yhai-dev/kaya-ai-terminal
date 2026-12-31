/** 轻量同步身份桥，避免listener静态导入派发引擎及其模块副作用。 */
let currentQueueTurn: () => object | null = () => null;

export function registerQueueTurnIdentity(read: () => object | null): void {
  currentQueueTurn = read;
}

/** 只用于进程内引用判等；不落盘、不进入wire。 */
export function captureQueueTurnIdentity(): object | null {
  return currentQueueTurn();
}
