const watchedApp = computer.getApp(APP);
const form = (await watchedApp.listWindows()).find(w => w.title === 'Fixture Form');
if (!form) throw Error('Fixture Form not found');
const ack = await watchedApp.watch({ windowId: form.id });
if (!JSON.stringify(ack).includes('Watching window')) throw Error('No watch acknowledgment');
