// Tiny demo web server: prints a ready line, answers on PORT.
const http = require("http");
const port = Number(process.env.PORT || 18002);
console.log("\x1b[36mcompiling...\x1b[0m");
setTimeout(() => {
  http.createServer((req, res) => res.end("demo web ok\n")).listen(port, "localhost", () =>
    console.log(`\x1b[32mready\x1b[0m on http://localhost:${port}`));
}, 800);
