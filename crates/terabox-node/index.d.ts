export class TeraBoxError extends Error {
  readonly code: string;
  constructor(code: string, message: string);
}

export class CancelToken {
  constructor();
  cancel(): void;
  isCancelled(): boolean;
}

export type NumericId = string | number | bigint;

export interface CreateOptions {
  configDir?: string;
  stateDir?: string;
  wireDump?: string;
  noKeyring?: boolean;
}

export interface AccountOptions {
  account?: string;
}

export interface CancelOptions {
  signal?: AbortSignal;
  cancelToken?: CancelToken;
}

export interface LogoutOptions extends AccountOptions {
  all?: boolean;
}

export interface LoginOptions {
  asName?: string;
  force?: boolean;
  savePassword?: boolean;
}

export interface CaptchaOptions extends AccountOptions {
  savePassword?: boolean;
}

export type LoginResult =
  | { status: 'authenticated'; account: string; email: string }
  | { status: 'needs_code'; account: string; expires_at: number }
  | { status: 'needs_captcha'; account: string; saved_to: string; image_base64: string };

export interface PendingAuthResult {
  account: string;
  pending: Record<string, unknown> | null;
}

export interface LsOptions extends AccountOptions {
  limit?: number;
  live?: boolean;
}

export interface SearchOptions extends AccountOptions {
  dir?: string;
  noRecursion?: boolean;
  foldersOnly?: boolean;
  limit?: number;
  live?: boolean;
}

export interface LinkOptions {
  password?: string;
  perDir?: number;
  depth?: number;
  maxRequests?: number;
}

export interface ProgressEvent {
  event: string;
  [key: string]: unknown;
}

export interface GetOptions extends AccountOptions, CancelOptions {
  to?: string;
  password?: string;
  force?: boolean;
  recursive?: boolean;
  allowRoot?: boolean;
  depth?: number;
  concurrency?: number;
  preCount?: boolean;
  spans?: number;
  saveTo?: string;
  keepCopy?: boolean;
  noSolveCaptcha?: boolean;
  dryRun?: boolean;
  onProgress?: (event: ProgressEvent) => void;
}

export interface PutOptions extends AccountOptions, CancelOptions {
  force?: boolean;
  recursive?: boolean;
  concurrency?: number;
  dryRun?: boolean;
  onProgress?: (event: ProgressEvent) => void;
}

export interface ShareCreateOptions extends AccountOptions {
  period?: number;
  password?: string;
}

export interface ShareSaveOptions extends AccountOptions, CancelOptions {
  password?: string;
  noSolveCaptcha?: boolean;
}

export interface ListLimitOptions extends AccountOptions {
  limit?: number;
}

export interface DupesOptions extends AccountOptions, CancelOptions {
  recursive?: boolean;
}

export interface TransfersCleanOptions {
  force?: boolean;
  dryRun?: boolean;
}

export interface MoveItem {
  from: string;
  to: string;
}

export interface MoveReport {
  moved: MoveItem[];
}

export interface CopyItem {
  from: string;
  to: string;
}

export interface CopyReport {
  copied: CopyItem[];
}

export interface MkdirReport {
  created: string;
}

export interface RenameReport {
  from: string;
  to: string;
}

export interface DeleteReport {
  deleted: string[];
  failures: Array<{ path: string; reason: string }>;
}

export class TeraBoxClient {
  static create(options?: CreateOptions): Promise<TeraBoxClient>;

  authLogin(email: string, password: string, options?: LoginOptions): Promise<LoginResult>;
  authResumeCode(code: string, options?: AccountOptions): Promise<LoginResult>;
  authCaptcha(password: string, answer: string, options?: CaptchaOptions): Promise<LoginResult>;
  authPending(options?: AccountOptions): Promise<PendingAuthResult>;
  authStatus(options?: AccountOptions): Promise<Record<string, unknown>>;
  authList(): Array<Record<string, unknown>>;
  authSwitch(name: string): string;
  authLogout(options?: LogoutOptions): string[];

  ls(path?: string, options?: LsOptions): Promise<Record<string, unknown>>;
  search(key: string, options?: SearchOptions): Promise<Record<string, unknown>>;
  link(link: string, options?: LinkOptions): Promise<Record<string, unknown>>;

  get(source: string, options?: GetOptions): Promise<Record<string, unknown>>;
  put(
    sources: string | string[],
    to: string,
    options?: PutOptions
  ): Promise<Record<string, unknown>>;

  mkdir(path: string, options?: AccountOptions): Promise<MkdirReport>;
  rename(path: string, newname: string, options?: AccountOptions): Promise<RenameReport>;
  mv(paths: string | string[], dest: string, options?: AccountOptions): Promise<MoveReport>;
  cp(paths: string | string[], dest: string, options?: AccountOptions): Promise<CopyReport>;
  del(paths: string | string[], options?: AccountOptions): Promise<DeleteReport>;

  shareCreate(
    paths: string | string[],
    options?: ShareCreateOptions
  ): Promise<Record<string, unknown>>;
  shareSave(
    link: string,
    to?: string,
    options?: ShareSaveOptions
  ): Promise<Record<string, unknown>>;
  shareList(options?: ListLimitOptions): Promise<Record<string, unknown>>;
  shareCancel(shareIds: NumericId[], options?: AccountOptions): Promise<Record<string, unknown>>;

  trashList(options?: ListLimitOptions): Promise<Array<Record<string, unknown>>>;
  trashRestore(fsIds: NumericId[], options?: AccountOptions): Promise<Record<string, unknown>>;
  trashDelete(fsIds: NumericId[], options?: AccountOptions): Promise<Record<string, unknown>>;
  trashClear(options?: AccountOptions): Promise<Record<string, unknown>>;

  du(path?: string, options?: AccountOptions & CancelOptions): Promise<Record<string, unknown>>;
  dupes(path?: string, options?: DupesOptions): Promise<Record<string, unknown>>;

  transfersList(): Array<Record<string, unknown>>;
  transfersClean(
    olderThanSecs: number,
    options?: TransfersCleanOptions
  ): Record<string, unknown>;
  cacheClear(options?: AccountOptions): Record<string, unknown>;
}

export function isMusl(): boolean;
export function platformKey(): string;
