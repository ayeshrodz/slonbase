// Correctness only (names and hook dependencies), no style: `npm run lint` (see README.md).
// Files are relative to the repository's root, where the script runs.
import globals from "globals";
import reactHooks from "eslint-plugin-react-hooks";

export default [
  { ignores: ["ui/app/vendor/**"] },
  {
    files: ["ui/app/**/*.js", "src/js/*.js"],
    languageOptions: { ecmaVersion: 2024 },
    linterOptions: { reportUnusedDisableDirectives: "error" },
    rules: {
      "no-undef": "error",
      // (`const { id, ...rest } = x` names what it leaves out)
      "no-unused-vars": ["error", { ignoreRestSiblings: true }],
    },
  },
  {
    files: ["ui/app/**/*.js"],
    languageOptions: { sourceType: "module", globals: globals.browser },
    plugins: { "react-hooks": reactHooks },
    rules: { "react-hooks/rules-of-hooks": "error", "react-hooks/exhaustive-deps": "error" },
  },
  {
    files: ["src/js/*.js"],
    languageOptions: { sourceType: "script" },
  },
  {
    // defined by prelude.js itself, on the runtime's global object
    files: ["src/js/prelude.js"],
    languageOptions: { globals: { console: "readonly" } },
  },
];
