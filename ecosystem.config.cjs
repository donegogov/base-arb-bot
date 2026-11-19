// pm2 start ecosystem.config.cjs
// Stavi go vo root (v2/), kade se .env, .cjs fajlovite i arb-bot/.
const path = require('path');
const ROOT = __dirname;

module.exports = {
  apps: [
    {
      // Rust botot. Go chita .env i pools_with_routes.json od cwd (ROOT).
      name: 'arb-bot',
      script: path.join(ROOT, 'arb-bot/target/release/arb-bot'),
      interpreter: 'none', // binaren fajl, ne Node
      cwd: ROOT,
      autorestart: true,
      restart_delay: 5000,
      max_restarts: 50,
      // JSON-ot se chita samo pri start -> restart 30 min posle generatorot
      cron_restart: '30 */6 * * *',
      env: { NO_COLOR: '1' }, // bez ANSI boi vo log fajlovite
      time: true, // timestamp na sekoja linija
    },
    {
      // Generator na ruti: GT + verify + ruti -> pools_with_routes.json, na sekoi 6 chasa.
      name: 'routes-gen',
      script: path.join(ROOT, 'getRoutesForPoolsGeckoBase.cjs'),
      cwd: ROOT,
      autorestart: false, // zavrshuva sam; cron go startuva pak
      cron_restart: '0 */6 * * *',
      time: true,
    },
  ],
};

