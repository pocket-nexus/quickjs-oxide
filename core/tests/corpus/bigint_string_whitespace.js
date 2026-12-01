// U+00A0 is ECMAScript whitespace. U+0085 (NEXT LINE) is not.
if (BigInt("\u00a01") !== 1n) throw new Error("expected U+00A0 to be trimmed");

const input = "\u00851";
let rejected = false;
try {
    BigInt(input);
} catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    rejected = true;
}
if (!rejected) throw new Error("BigInt accepted U+0085 before a digit");
if (1n == input) throw new Error("1n compared equal to an invalid integer string");
