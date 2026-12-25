// One namespace, one scenario at a time. Started by run.mjs through ns.sh; jobs come and results go over the IPC channel.

import { writeFileSync } from 'node:fs';
import { Provider, HOSTS } from './provider.mjs';
import { Scene, loadScenarios, sleep, writeFakes, ROOT } from './harness.mjs';

const SAMPLE = process.env.TC_SAMPLE;
const { generateCertChain } = await import(`${SAMPLE}/src/x509.js`);

const chain = generateCertChain([...Object.keys(HOSTS), '*.test']);
const caPath = `${ROOT}/ca.pem`;
writeFileSync(caPath, chain.caCertPem);
writeFakes(process.execPath);

const provider = new Provider({ key: chain.leafKeyPem, cert: chain.leafCertPem });
await provider.start();
const scenarios = await loadScenarios();

const SLOT = 900_000;

async function runJob({ name, side }) {
  const def = scenarios.find((s) => s.name === name);
  // A run which crosses a quarter of an hour would book its usage in two slots.
  const left = SLOT - (Date.now() % SLOT);
  if (left < (def.options.slow ? 220_000 : 15_000)) await sleep(left + 50);
  const scene = new Scene(def, side, provider, { caPath, node: { cmd: [process.execPath, `${SAMPLE}/src/index.js`] } });
  let error = null;
  let timer;
  try {
    await Promise.race([
      def.run(scene, provider),
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('the scenario did not end in time')), def.options.timeout ?? 60_000); }),
    ]);
  } catch (e) { error = e; }
  clearTimeout(timer);
  return scene.finish(error);
}

process.on('uncaughtException', (e) => { process.send({ crash: String(e?.stack || e) }); });
process.on('unhandledRejection', (e) => { process.send({ crash: String(e?.stack || e) }); });
process.on('disconnect', () => process.exit(0));
process.on('message', async (job) => {
  if (job.quit) process.exit(0);
  let result;
  try { result = await runJob(job); } catch (e) { result = { error: String(e?.stack || e), doc: null, rules: [], escapes: [], ms: 0 }; }
  process.send({ id: job.id, result });
});
process.send({ ready: true });
