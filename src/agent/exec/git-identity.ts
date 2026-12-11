/**
 * 机器人贡献者：开启后 MeowCode 里的 git 提交都会带上
 * `Co-authored-by: meowcode-bot[bot] <365041449+meowcode-bot[bot]@users.noreply.github.com>`，
 * 作者与提交者仍然是用户自己（与 capy-ai[bot] 的提交同款写法）。
 *
 * git 没有给 co-author 用的环境变量，所以靠注入 core.hooksPath 实现：
 * 钩子目录由桌面主进程写好（desktop/main.cjs）并通过 MEOWCODE_GIT_HOOKS_DIR 传进来。
 * 缺目录就什么都不做——独立跑 server（dev）时没有设置页，自然也没有这个开关。
 */
const HOOKS_DIR = (process.env.MEOWCODE_GIT_HOOKS_DIR ?? "").trim();

let enabled = process.env.MEOWCODE_BOT_CONTRIBUTOR === "1" && HOOKS_DIR.length > 0;

export function setBotContributorEnabled(value: boolean): void {
  enabled = value === true && HOOKS_DIR.length > 0;
}

export function isBotContributorEnabled(): boolean {
  return enabled;
}

/**
 * 开启时把 core.hooksPath 指到 MeowCode 的钩子目录；关闭时原样返回，不碰用户自己的 git 配置。
 * 必须套在 commandEnv() 外面：那里会剔掉一部分变量，套在里面会被清掉。
 */
export function withBotIdentityEnv(env: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  if (!enabled) return env;
  // 环境里已有的 GIT_CONFIG_* 会和注入的撞车（Windows 不区分大小写），先清掉
  for (const key of Object.keys(env)) {
    if (/^GIT_CONFIG_(COUNT|KEY_\d+|VALUE_\d+)$/i.test(key)) delete env[key];
  }
  env.GIT_CONFIG_COUNT = "1";
  env.GIT_CONFIG_KEY_0 = "core.hooksPath";
  env.GIT_CONFIG_VALUE_0 = HOOKS_DIR;
  return env;
}
