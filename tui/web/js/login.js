// Signing in with the token; see login.html.
const form = document.querySelector('form');
const box = form.querySelector('input');
const button = form.querySelector('button');
const note = document.querySelector('[role=alert]');

form.addEventListener('submit', async (event) => {
  event.preventDefault();
  const token = box.value.trim();
  if (!token) return box.focus();
  button.disabled = true;
  note.textContent = '';
  try {
    const answer = await fetch('/api/v2/login', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ token }),
    });
    // The same address again, now with the cookie: links keep working.
    if (answer.ok) return location.reload();
    const { error } = await answer.json().catch(() => ({}));
    note.textContent = error || `Signing in failed (${answer.status}).`;
    box.select();
  } catch {
    note.textContent = 'Orchestra does not answer.';
  }
  button.disabled = false;
});
