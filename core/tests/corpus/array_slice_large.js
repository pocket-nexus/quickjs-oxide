// Array.prototype.slice on arrays longer than ArrayCreate's up-front
// reserve (65,536 slots): the dense fast path must give the result storage
// for every element it copies (it used to write past the reserve, panicking
// or overwriting other objects' slots). The sizes straddle the reserve.
function same(b, from, count) {
  if (b.length !== count) return 'length ' + b.length;
  for (var i = 0; i < count; i++) {
    if (!(i in b) || b[i] !== from + i) return 'at ' + i + ': ' + b[i];
  }
  return 'ok';
}
var sizes = [65535, 65536, 65537, 70000];
for (var k = 0; k < sizes.length; k++) {
  var n = sizes[k];
  var a = new Array(n);
  for (var i = 0; i < n; i++) a[i] = i;
  print(n, same(a.slice(0), 0, n), same(a.slice(1), 1, n - 1), same(a.slice(0, 10), 0, 10),
    same(a.slice(n - 70000 > 0 ? n - 70000 : 0, n - 1), n - 70000 > 0 ? n - 70000 : 0, Math.min(n, 70000) - 1),
    same(a.slice(-65537), n - 65537 > 0 ? n - 65537 : 0, Math.min(n, 65537)));
  var f = new Array(n).fill(1).slice(1);
  print(n, f.length, f[f.length - 1], f.includes(undefined));
  // Holes stay holes, including a tail with no storage behind it.
  var h = new Array(n); h[0] = 'first'; h[n - 1] = 'last';
  var hs = h.slice(0);
  print(n, hs.length, hs[0], hs[n - 1], 1 in hs, (n - 2) in hs);
  var t = new Array(n); t[0] = 'only';
  var ts = t.slice(0);
  print(n, ts.length, ts[0], (n - 1) in ts);
  ts[n - 1] = 'grown';
  print(n, ts[n - 1], ts.length, ts.slice(n - 1)[0]);
}
// Longer arrays (1e5, 1e6, 19,670,425) are in `tests/embedding_api.rs`
// (`array_slice_large`), which the gc-stress runs skip.
