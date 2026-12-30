// Campo de letras em WebGL2: um único desenho instanciado, como o Koda faz com o texto.
// Três formas: a marca K, um túnel de linhas e o código dentro da janela.
(() => {
  const { clamp } = Koda;
  const CHARS = Array.from({ length: 94 }, (_, i) => String.fromCharCode(33 + i));
  const FONT = 'ui-monospace, "Cascadia Code", "SF Mono", Menlo, Consolas, monospace';
  const SOURCE = 'pub fn insert(&mut self, at: ByteOffset, text: &str) -> Result<(), EditError> { let root = self.root.clone(); match root.split(at) { Some((left, right)) => self.root = left.join(text).join(right), None => return Err(EditError::OutOfBounds(at)) } Ok(()) } const _: () = assert!(size_of::<QuadInstance>() == 32); impl Viewport2D { pub fn rows(&self) -> Range<usize> { self.top..self.top + self.height } }'.replace(/ /g, '');

  const VERTEX = `#version 300 es
precision highp float;
layout(location=0) in vec4 aMark;    // x, y, z na marca + camada (0 frente, 1 fundo)
layout(location=1) in vec2 aTunnel;  // volta (0..1), profundidade (0..1)
layout(location=2) in vec3 aCode;    // x, y em px + 1 se tem lugar no código
layout(location=3) in vec4 aSeed;    // acaso, acaso, letra, tom
uniform vec2 uRes, uCenter, uPointer, uCell, uMid;
uniform vec4 uP;                     // marca->túnel, túnel->código, tempo, avanço
uniform vec2 uTilt;
uniform float uScale, uPush, uDim;
uniform vec2 uMark;                  // meia largura e meia altura da letra na marca
out vec2 vUv; out vec4 vColor;
const float PI = 3.14159265;
float hash(float n){ return fract(sin(n * 91.3458) * 47453.5453); }
float ease(float t){ return t < .5 ? 4.*t*t*t : 1. - pow(-2.*t + 2., 3.) / 2.; }
vec2 wall(float a){
  vec2 d = vec2(cos(a), sin(a));
  float k = pow(pow(abs(d.x), 5.) + pow(abs(d.y), 5.), -.2);
  return d * k;
}
vec2 mark(vec3 p){
  float cy = cos(uTilt.x), sy = sin(uTilt.x), cx = cos(uTilt.y), sx = sin(uTilt.y);
  p = vec3(p.x*cy + p.z*sy, p.y, -p.x*sy + p.z*cy);
  p = vec3(p.x, p.y*cx - p.z*sx, p.y*sx + p.z*cx);
  return uCenter + vec2(p.x, -p.y) * uScale * (4.2 / (4.2 - p.z));
}
vec3 bore(float turn, float depth){
  float z = .42 + depth * 9.;
  float a = turn * 2. * PI + depth * .55 + sin(uP.z * .16) * .3;
  vec2 bend = vec2(sin(depth*2.6 + uP.z*.32), cos(depth*2.1 + uP.z*.26)) * depth * depth * 2.6;
  vec2 q = wall(a) * vec2(1.75, 1.08) + bend;
  return vec3(uMid + q / z * uRes.y * .62, z);
}
void main(){
  vec2 c = vec2(gl_VertexID & 1, gl_VertexID >> 1) - .5;
  float t1 = ease(clamp(uP.x * 1.7 - aSeed.x * .7, 0., 1.));
  float t2 = ease(clamp(uP.y * 1.6 - aSeed.y * .6, 0., 1.));
  float fly = sin(PI * t1) + sin(PI * t2);

  vec2 at = mark(aMark.xyz);
  vec2 away = at - uPointer;
  float near = exp(-dot(away, away) / (uScale * uScale * .075)) * uPush * (1. - t1);
  vec2 shove = normalize(away + .001) * near * uScale * .3;
  float spin = near * (aSeed.x - .5) * 5.;
  mat2 r = mat2(cos(spin), sin(spin), -sin(spin), cos(spin));
  vec2 a = mark(aMark.xyz + vec3(r * (c * vec2(1., -1.) * uMark * 2.), near * .5)) + shove;

  float depth = fract(aTunnel.y - uP.w);
  vec3 b0 = bore(aTunnel.x, depth);
  vec3 b1 = bore(aTunnel.x - c.x * .0098, depth - c.y * .0105);
  vec2 p = mix(a, b1.xy, t1);

  vec2 code = aCode.xy + c * uCell;
  vec2 out2 = mix(p, mix(p + (b0.xy - uMid) * 1.4, code, aCode.z), t2);
  vec2 q = vec2(aSeed.x - .5, aSeed.y - .5) * sin(PI * t2) * 160. * aCode.z;
  p = out2 + q;

  float beat = floor(uP.z * (3. + aSeed.x * 4.) + aSeed.y * 40.);
  float swap = step(.965 - fly * .5, hash(beat + aSeed.x * 311.)) * (1. - step(.999, t2));
  float glyph = mix(aSeed.z, floor(hash(beat * 1.7 + aSeed.y) * 94.), swap);
  vUv = (vec2(mod(glyph, 16.), floor(glyph / 16.)) + c + .5) / vec2(16., 6.);

  vec3 lime = vec3(.639, .906, .427);
  float scan = pow(.5 + .5 * sin(aMark.y * 2.4 + uP.z * 1.1), 10.);
  float front = 1. - aMark.w;
  vec3 cA = mix(mix(vec3(.62), vec3(1.), front * .4), lime, step(.99, front));
  float oA = mix(.24, .95, step(.99, front)) * (.62 + .38 * hash(aSeed.x * 77.)) + scan * .3 * front;
  cA = mix(cA, vec3(1.), max(near * .9, scan * .45 * step(.99, front)));
  vec3 cB = mix(vec3(.92), lime, step(.8, aSeed.w));
  float oB = smoothstep(1., .45, depth) * smoothstep(.0, .07, depth) * (.35 + .65 * aSeed.x);
  vec3 cC = aSeed.w > .75 ? lime : aSeed.w > .45 ? vec3(1.) : vec3(.78);
  vec3 col = mix(mix(cA, cB, t1), cC, t2 * aCode.z);
  float o = mix(mix(oA, oB, t1), aCode.z, t2);
  vColor = vec4(col, o * uDim);
  gl_Position = vec4(p / uRes * vec2(2., -2.) + vec2(-1., 1.), 0., 1.);
}`;
  const FRAGMENT = `#version 300 es
precision mediump float;
uniform sampler2D uAtlas;
in vec2 vUv; in vec4 vColor; out vec4 color;
void main(){ float a = texture(uAtlas, vUv).r * vColor.a; if (a < .01) discard; color = vec4(vColor.rgb * a, a); }`;

  function atlas(gl) {
    const canvas = document.createElement('canvas');
    const c = canvas.getContext('2d', { willReadFrequently: true });
    c.font = `600 72px ${FONT}`;
    const w = Math.ceil(c.measureText('M').width) + 6;
    const h = 96;
    canvas.width = w * 16;
    canvas.height = h * 6;
    c.fillRect(0, 0, canvas.width, canvas.height);
    c.font = `600 72px ${FONT}`;
    c.fillStyle = '#fff';
    c.textAlign = 'center';
    c.textBaseline = 'alphabetic';
    CHARS.forEach((char, i) => c.fillText(char, (i % 16 + .5) * w, Math.floor(i / 16) * h + 68));
    gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, gl.RED, gl.UNSIGNED_BYTE, canvas);
    gl.generateMipmap(gl.TEXTURE_2D);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    return { ratio: w / h, em: 72 / h, wide: w / 72 };
  }

  // Área do K de packaging/icons/koda.svg, na grade de 64.
  function inside(x, y) {
    if (y < 12 || y > 52) return false;
    if (x >= 12 && x <= 20) return true;
    const reach = 24.2 + Math.abs(y - 32) * 1.0;
    return x >= reach && x <= reach + 10.6;
  }

  function build(ratio, small) {
    const h = small ? 1.24 : .94;
    const w = h * ratio * .96;
    const layers = small ? 4 : 5;
    const spots = [];
    for (let layer = layers - 1; layer >= 0; layer--) {
      for (let y = 12 + h / 2, row = 0; y < 52; y += h, row++) {
        for (let x = 12 + w / 2, col = 0; x < 55; x += w, col++) {
          if (inside(x, y)) spots.push([(x - 33.5) / 20, (32 - y) / 20, (layers / 2 - layer) * .085, layer / (layers - 1), row * 61 + col]);
        }
      }
    }
    return { spots, half: [w / 40, h / 40], front: spots.filter(s => s[3] === 0).length };
  }

  function program(gl) {
    const make = (type, source) => {
      const shader = gl.createShader(type);
      gl.shaderSource(shader, source);
      gl.compileShader(shader);
      if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(shader));
      return shader;
    };
    const p = gl.createProgram();
    gl.attachShader(p, make(gl.VERTEX_SHADER, VERTEX));
    gl.attachShader(p, make(gl.FRAGMENT_SHADER, FRAGMENT));
    gl.linkProgram(p);
    if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p));
    gl.useProgram(p);
    return name => gl.getUniformLocation(p, name);
  }

  Koda.glyphs = function glyphs(canvas, small) {
    const gl = canvas.getContext('webgl2', { alpha: true, antialias: false, powerPreference: 'low-power' });
    if (!gl) return null;
    const at = program(gl);
    const cell = atlas(gl);
    const { spots, half, front } = build(cell.ratio, small);
    const count = spots.length;
    const around = small ? 72 : 100;
    const rings = Math.ceil(count / around);
    const order = spots.map((_, i) => i).sort((a, b) => Math.sin(a * 12.9) - Math.sin(b * 12.9));
    const data = { mark: new Float32Array(count * 4), tunnel: new Float32Array(count * 2), code: new Float32Array(count * 3), seed: new Float32Array(count * 4) };
    spots.forEach((spot, i) => {
      const slot = order[i];
      data.mark.set(spot.slice(0, 4), i * 4);
      data.tunnel.set([(slot % around) / around, Math.floor(slot / around) / rings], i * 2);
      const letter = SOURCE.charCodeAt((spot[4] + i) % SOURCE.length) - 33;
      data.seed.set([Math.random(), Math.random(), letter, Math.random()], i * 4);
    });
    const buffers = {};
    [['mark', 4], ['tunnel', 2], ['code', 3], ['seed', 4]].forEach(([name, size], index) => {
      buffers[name] = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, buffers[name]);
      gl.bufferData(gl.ARRAY_BUFFER, data[name], gl.DYNAMIC_DRAW);
      gl.enableVertexAttribArray(index);
      gl.vertexAttribPointer(index, size, gl.FLOAT, false, 0, 0);
      gl.vertexAttribDivisor(index, 1);
    });
    const u = Object.fromEntries(['uRes', 'uCenter', 'uPointer', 'uCell', 'uMid', 'uP', 'uTilt', 'uScale', 'uPush', 'uDim', 'uMark'].map(n => [n, at(n)]));
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    gl.uniform2f(u.uMark, half[0], half[1]);
    let size = [1, 1];

    return {
      count,
      resize(width, height) {
        const dpr = Math.min(devicePixelRatio || 1, small ? 2 : 1.75);
        size = [width, height];
        canvas.width = Math.round(width * dpr);
        canvas.height = Math.round(height * dpr);
        gl.viewport(0, 0, canvas.width, canvas.height);
        gl.uniform2f(u.uRes, width, height);
        gl.uniform2f(u.uMid, width / 2, height / 2);
      },
      // letters: [{ char, tone, x, y }] no espaço do palco. A frente do K vira o código.
      code(letters, fontSize) {
        const step = Math.max(1, Math.floor(front / letters.length));
        data.code.fill(0);
        letters.slice(0, count).forEach((letter, n) => {
          const i = count - front + (n * step) % front + Math.floor(n * step / front);
          data.code.set([letter.x, letter.y, 1], i * 3);
          data.seed[i * 4 + 2] = letter.char.charCodeAt(0) - 33;
          data.seed[i * 4 + 3] = letter.tone;
        });
        for (const name of ['code', 'seed']) {
          gl.bindBuffer(gl.ARRAY_BUFFER, buffers[name]);
          gl.bufferSubData(gl.ARRAY_BUFFER, 0, data[name]);
        }
        const height = fontSize / cell.em;
        gl.uniform2f(u.uCell, height * cell.ratio, height);
      },
      draw(s) {
        gl.clearColor(0, 0, 0, 0);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.uniform2f(u.uCenter, s.x, s.y);
        gl.uniform2f(u.uPointer, s.px, s.py);
        gl.uniform4f(u.uP, clamp(s.p1), clamp(s.p2), s.time, s.flow);
        gl.uniform2f(u.uTilt, s.tx, s.ty);
        gl.uniform1f(u.uScale, s.scale);
        gl.uniform1f(u.uPush, s.push);
        gl.uniform1f(u.uDim, s.dim);
        gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, count);
      },
    };
  };
  Koda.MONO = FONT;
})();
