// Perceus uniqueness, in-place literal reuse, eager drop, escape saturation,
// and genuinely simultaneously-live spilled locals past the 256-register window.

var escapedSnapshot = null;

function step(s, limit, snapshotAt) {
  if (s.count === snapshotAt) {
    escapedSnapshot = s;
  }
  if (s.count < limit) {
    return { count: s.count + 1, sum: s.sum + s.count };
  }
  return s;
}

function runReuse() {
  let s = { count: 0, sum: 0 };
  for (let i = 0; i < 10; i = i + 1) {
    s = step(s, 8, 3);
  }
  let loopState = { x: 1, y: 2 };
  for (let j = 0; j < 5; j = j + 1) {
    loopState = { x: loopState.x + 1, y: loopState.y + loopState.x };
  }
  let acc = 0;
  for (let k = 0; k < 4; k = k + 1) {
    let tmp = { a: k + 1, b: k * 2 };
    acc = acc + tmp.a + tmp.b;
  }
  return [
    s.count,
    s.sum,
    escapedSnapshot.count,
    escapedSnapshot.sum,
    loopState.x,
    loopState.y,
    acc,
  ];
}

class PerceusVec2 {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
}

function runExpanded() {
  let sum = 0;
  for (let i = 0; i < 6; i = i + 1) {
    let v = new PerceusVec2(i, i + 1);
    let arr = [i, i + 2];
    let str = "k_" + i;
    let nested = { a: { x: i, y: i + 1 }, b: { z: i + 2, w: i + 3 } };
    sum = sum + v.x + v.y + arr[0] + arr[1] + str.length + nested.a.x + nested.b.w;
  }
  return sum;
}

// 260 simultaneously-live uncaptured locals + deep expression temporaries so
// `NewSpill`, `LoadSlot`, and `StoreSlot` stay exercised even with liveness
// register coalescing enabled.
function liveSpill(seed) {
  var a0 = seed + 0, a1 = seed + 1, a2 = seed + 2, a3 = seed + 3, a4 = seed + 4;
  var a5 = seed + 5, a6 = seed + 6, a7 = seed + 7, a8 = seed + 8, a9 = seed + 9;
  var a10 = seed + 10, a11 = seed + 11, a12 = seed + 12, a13 = seed + 13, a14 = seed + 14;
  var a15 = seed + 15, a16 = seed + 16, a17 = seed + 17, a18 = seed + 18, a19 = seed + 19;
  var a20 = seed + 20, a21 = seed + 21, a22 = seed + 22, a23 = seed + 23, a24 = seed + 24;
  var a25 = seed + 25, a26 = seed + 26, a27 = seed + 27, a28 = seed + 28, a29 = seed + 29;
  var a30 = seed + 30, a31 = seed + 31, a32 = seed + 32, a33 = seed + 33, a34 = seed + 34;
  var a35 = seed + 35, a36 = seed + 36, a37 = seed + 37, a38 = seed + 38, a39 = seed + 39;
  var a40 = seed + 40, a41 = seed + 41, a42 = seed + 42, a43 = seed + 43, a44 = seed + 44;
  var a45 = seed + 45, a46 = seed + 46, a47 = seed + 47, a48 = seed + 48, a49 = seed + 49;
  var a50 = seed + 50, a51 = seed + 51, a52 = seed + 52, a53 = seed + 53, a54 = seed + 54;
  var a55 = seed + 55, a56 = seed + 56, a57 = seed + 57, a58 = seed + 58, a59 = seed + 59;
  var a60 = seed + 60, a61 = seed + 61, a62 = seed + 62, a63 = seed + 63, a64 = seed + 64;
  var a65 = seed + 65, a66 = seed + 66, a67 = seed + 67, a68 = seed + 68, a69 = seed + 69;
  var a70 = seed + 70, a71 = seed + 71, a72 = seed + 72, a73 = seed + 73, a74 = seed + 74;
  var a75 = seed + 75, a76 = seed + 76, a77 = seed + 77, a78 = seed + 78, a79 = seed + 79;
  var a80 = seed + 80, a81 = seed + 81, a82 = seed + 82, a83 = seed + 83, a84 = seed + 84;
  var a85 = seed + 85, a86 = seed + 86, a87 = seed + 87, a88 = seed + 88, a89 = seed + 89;
  var a90 = seed + 90, a91 = seed + 91, a92 = seed + 92, a93 = seed + 93, a94 = seed + 94;
  var a95 = seed + 95, a96 = seed + 96, a97 = seed + 97, a98 = seed + 98, a99 = seed + 99;
  var a100 = seed + 100, a101 = seed + 101, a102 = seed + 102, a103 = seed + 103, a104 = seed + 104;
  var a105 = seed + 105, a106 = seed + 106, a107 = seed + 107, a108 = seed + 108, a109 = seed + 109;
  var a110 = seed + 110, a111 = seed + 111, a112 = seed + 112, a113 = seed + 113, a114 = seed + 114;
  var a115 = seed + 115, a116 = seed + 116, a117 = seed + 117, a118 = seed + 118, a119 = seed + 119;
  var a120 = seed + 120, a121 = seed + 121, a122 = seed + 122, a123 = seed + 123, a124 = seed + 124;
  var a125 = seed + 125, a126 = seed + 126, a127 = seed + 127, a128 = seed + 128, a129 = seed + 129;
  var a130 = seed + 130, a131 = seed + 131, a132 = seed + 132, a133 = seed + 133, a134 = seed + 134;
  var a135 = seed + 135, a136 = seed + 136, a137 = seed + 137, a138 = seed + 138, a139 = seed + 139;
  var a140 = seed + 140, a141 = seed + 141, a142 = seed + 142, a143 = seed + 143, a144 = seed + 144;
  var a145 = seed + 145, a146 = seed + 146, a147 = seed + 147, a148 = seed + 148, a149 = seed + 149;
  var a150 = seed + 150, a151 = seed + 151, a152 = seed + 152, a153 = seed + 153, a154 = seed + 154;
  var a155 = seed + 155, a156 = seed + 156, a157 = seed + 157, a158 = seed + 158, a159 = seed + 159;
  var a160 = seed + 160, a161 = seed + 161, a162 = seed + 162, a163 = seed + 163, a164 = seed + 164;
  var a165 = seed + 165, a166 = seed + 166, a167 = seed + 167, a168 = seed + 168, a169 = seed + 169;
  var a170 = seed + 170, a171 = seed + 171, a172 = seed + 172, a173 = seed + 173, a174 = seed + 174;
  var a175 = seed + 175, a176 = seed + 176, a177 = seed + 177, a178 = seed + 178, a179 = seed + 179;
  var a180 = seed + 180, a181 = seed + 181, a182 = seed + 182, a183 = seed + 183, a184 = seed + 184;
  var a185 = seed + 185, a186 = seed + 186, a187 = seed + 187, a188 = seed + 188, a189 = seed + 189;
  var a190 = seed + 190, a191 = seed + 191, a192 = seed + 192, a193 = seed + 193, a194 = seed + 194;
  var a195 = seed + 195, a196 = seed + 196, a197 = seed + 197, a198 = seed + 198, a199 = seed + 199;
  var a200 = seed + 200, a201 = seed + 201, a202 = seed + 202, a203 = seed + 203, a204 = seed + 204;
  var a205 = seed + 205, a206 = seed + 206, a207 = seed + 207, a208 = seed + 208, a209 = seed + 209;
  var a210 = seed + 210, a211 = seed + 211, a212 = seed + 212, a213 = seed + 213, a214 = seed + 214;
  var a215 = seed + 215, a216 = seed + 216, a217 = seed + 217, a218 = seed + 218, a219 = seed + 219;
  var a220 = seed + 220, a221 = seed + 221, a222 = seed + 222, a223 = seed + 223, a224 = seed + 224;
  var a225 = seed + 225, a226 = seed + 226, a227 = seed + 227, a228 = seed + 228, a229 = seed + 229;
  var a230 = seed + 230, a231 = seed + 231, a232 = seed + 232, a233 = seed + 233, a234 = seed + 234;
  var a235 = seed + 235, a236 = seed + 236, a237 = seed + 237, a238 = seed + 238, a239 = seed + 239;
  var a240 = seed + 240, a241 = seed + 241, a242 = seed + 242, a243 = seed + 243, a244 = seed + 244;
  var a245 = seed + 245, a246 = seed + 246, a247 = seed + 247, a248 = seed + 248, a249 = seed + 249;
  var a250 = seed + 250, a251 = seed + 251, a252 = seed + 252, a253 = seed + 253, a254 = seed + 254;
  var a255 = seed + 255, a256 = seed + 256, a257 = seed + 257, a258 = seed + 258, a259 = seed + 259;
  a258 = a258 + 1;
  return [
    a0, a1, a2, a3, a4, a5, a6, a7, a8, a9,
    a10, a11, a12, a13, a14, a15, a16, a17, a18, a19,
    a20, a21, a22, a23, a24, a25, a26, a27, a28, a29,
    a30, a31, a32, a33, a34, a35, a36, a37, a38, a39,
    a40, a41, a42, a43, a44, a45, a46, a47, a48, a49,
    a50, a51, a52, a53, a54, a55, a56, a57, a58, a59,
    a60, a61, a62, a63, a64, a65, a66, a67, a68, a69,
    a70, a71, a72, a73, a74, a75, a76, a77, a78, a79,
    a80, a81, a82, a83, a84, a85, a86, a87, a88, a89,
    a90, a91, a92, a93, a94, a95, a96, a97, a98, a99,
    a100, a101, a102, a103, a104, a105, a106, a107, a108, a109,
    a110, a111, a112, a113, a114, a115, a116, a117, a118, a119,
    a120, a121, a122, a123, a124, a125, a126, a127, a128, a129,
    a130, a131, a132, a133, a134, a135, a136, a137, a138, a139,
    a140, a141, a142, a143, a144, a145, a146, a147, a148, a149,
    a150, a151, a152, a153, a154, a155, a156, a157, a158, a159,
    a160, a161, a162, a163, a164, a165, a166, a167, a168, a169,
    a170, a171, a172, a173, a174, a175, a176, a177, a178, a179,
    a180, a181, a182, a183, a184, a185, a186, a187, a188, a189,
    a190, a191, a192, a193, a194, a195, a196, a197, a198, a199,
    a200, a201, a202, a203, a204, a205, a206, a207, a208, a209,
    a210, a211, a212, a213, a214, a215, a216, a217, a218, a219,
    a220, a221, a222, a223, a224, a225, a226, a227, a228, a229,
    a230, a231, a232, a233, a234, a235, a236, a237, a238, a239,
    a240, a241, a242, a243, a244, a245, a246, a247, a248, a249,
    a250, a251, a252, a253, a254, a255, a256, a257, a258, a259,
  ];
}

function readBorrowed(acc, m) {
  return acc + m.count + m.sum;
}

function stepSpread(s, delta) {
  const { count, sum } = s;
  return { ...s, count: count + delta, sum: sum + count };
}

function runSpreadAndBorrow() {
  let s = { count: 0, sum: 0, tag: 7 };
  let total = 0;
  for (let i = 0; i < 6; i = i + 1) {
    s = stepSpread(s, 1);
    total = readBorrowed(total, s);
  }
  return [s.count, s.sum, s.tag, total];
}

var res = runReuse();
print(res[0], res[1], res[2], res[3], res[4], res[5], res[6]);
print(runExpanded());
var sp = liveSpill(10);
print(sp.length, sp[0], sp[258], sp[259]);
var sb = runSpreadAndBorrow();
print(sb[0], sb[1], sb[2], sb[3]);
