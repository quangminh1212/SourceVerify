// Regenerates golden_signals.json from the ORIGINAL TypeScript analyzer (src/lib/serverAnalyzer.ts).
// Usage (Node >= 22.6 with type stripping, from the repo root):
//   node --experimental-strip-types server/tests/fixtures/gen_golden.mjs > server/tests/fixtures/golden_signals.json
// The pixel generator below is mirrored exactly in server/tests/parity.rs.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";
const here = path.dirname(fileURLToPath(import.meta.url));
const src = fs.readFileSync(path.join(here, "../../../src/lib/serverAnalyzer.ts"), "utf8").replace(/^function /gm, "export function ");
const tmp = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "sv-golden-")), "sa.ts");
fs.writeFileSync(tmp, src);
const sa = await import(pathToFileURL(tmp).href);
function px(w,h,seed,amp){const a=new Uint8ClampedArray(w*h*4);for(let y=0;y<h;y++)for(let x=0;x<w;x++){const hs=(Math.imul(x,73856093)^Math.imul(y,19349663)^Math.imul(seed,83492791))>>>0;const i=(y*w+x)*4;for(let c=0;c<3;c++){a[i+c]=(x*3+y*2+c*40+((hs>>>(c*5))&31)*amp)%256;}a[i+3]=255;}return a;}
const cases=[[97,61,1,1,0.4],[300,200,2,3,0.05],[640,480,3,0,0.1],[1,1,4,1,0.4],[2,2,5,1,0.2],[64,64,6,2,0.3],[33,500,7,4,0.02],[1024,768,8,6,0.2],[5,300,9,2,0.35],[257,129,10,0,0.28],[512,512,11,9,0.06],[400,300,12,12,0.45]];
const out=[];
for(const [w,h,seed,amp,f] of cases){const p=px(w,h,seed,amp);
 const sigs=[sa.analyzeSpectralNyquist(p,w,h),sa.analyzeNoiseResidual(p,w,h),sa.analyzeEdgeCoherence(p,w,h),sa.analyzeGradientMicroTexture(p,w,h),sa.analyzeColorCorrelation(p,w,h),sa.analyzeCompressionDensity({width:w,height:h,fileSize:Math.floor(w*h*f)+1}),sa.analyzeMetadata("sony_midjourney.jpg")];
 const v=sa.calculateVerdict(sigs);
 out.push({w,h,seed,amp,f,scores:sigs.map(s=>[s.name,s.score,s.weight]),verdict:v});}
console.log(JSON.stringify(out));
