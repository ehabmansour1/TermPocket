// Side-effect module, imported FIRST by ptyhost.js (the v1 terminal host reference): every old VSCONTROL_*
// environment variable (TermPocket used to be called "VS Control") is copied to its TERMPOCKET_* name unless
// that is set, before any other module reads process.env. (The 1.x agent's legacyEnv.js, moved here when the
// Node engine was removed, m67 WP7 Phase C.)
import { applyLegacyEnv } from './env.js';

applyLegacyEnv(process.env);
