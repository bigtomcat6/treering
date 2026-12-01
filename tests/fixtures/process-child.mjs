const mode = process.argv[2];
if (mode === 'hang') setInterval(() => {}, 1000);
else if (mode === 'diagnostic-hang') {
  process.stderr.write('fixture diagnostic');
  setInterval(() => {}, 1000);
}
else if (mode === 'flood' || mode === 'stdout' || mode === 'stderr') {
  const block = Buffer.alloc(4096, 65);
  for (let i = 0; i < 128; i++) {
    if (mode !== 'stderr') process.stdout.write(block);
    if (mode !== 'stdout') process.stderr.write(block);
  }
} else if (mode === 'env') {
  process.stdout.write(JSON.stringify(Object.fromEntries(Object.entries(process.env).filter(([k]) => k.startsWith('GIT_')))));
} else if (mode === 'echo') {
  process.stdin.pipe(process.stdout);
} else if (mode === 'short-hang') setTimeout(() => {}, 200);
else if (mode === 'exit0-limit') {
  process.stdout.write(Buffer.alloc(1025, 65));
  process.stderr.write(Buffer.alloc(1025, 66));
}
else process.exit(7);
