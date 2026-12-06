import { config as upstreamConfig, task as upstreamTask } from './tti.bench.ts';
import { checkNodeLogging, evidenceConfig, evidenceTask } from './evidence.ts';

export { beforeExit } from './tti.bench.ts';

await checkNodeLogging();
export const config = evidenceConfig(upstreamConfig, new URL('../../results/burst_tti/latest.json', import.meta.url));
export const task = evidenceTask('burst', upstreamTask);
