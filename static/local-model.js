const runnerTutorial = document.getElementById('local-model');
if (runnerTutorial) {
  const runnerButtons = [...runnerTutorial.querySelectorAll('[data-runner-choice]')];

  function showRunner(runner) {
    runnerTutorial.dataset.runner = runner;
    runnerButtons.forEach((button) => {
      button.setAttribute('aria-pressed', String(button.dataset.runnerChoice === runner));
    });
  }

  runnerButtons.forEach((button) => {
    button.addEventListener('click', () => showRunner(button.dataset.runnerChoice));
  });
  showRunner('ollama');
}
