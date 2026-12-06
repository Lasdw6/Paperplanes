import { config as upstreamConfig, task as upstreamTask } from './tti.bench.ts';
import { evidenceConfig, evidenceTask, preflightNodeLogging } from './evidence.ts';

export { beforeExit } from './tti.bench.ts';

await preflightNodeLogging();
export const config = evidenceConfig(upstreamConfig, new URL('../../results/burst_tti/latest.json', import.meta.url));
export const task = evidenceTask('burst', upstreamTask);
