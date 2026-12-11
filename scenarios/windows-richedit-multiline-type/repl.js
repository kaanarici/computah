// Windows Notepad's editor is a RichEdit control whose UIA value ends each paragraph with a bare \r.
// Typing a value with \n lands as two paragraphs; the driver must confirm it, not report suspected_noop.
const a = computer.getApp(APP);
const { nodes } = await a.readNodes();
const ed = nodes.find((n) => n.role === 'document' || n.role === 'text_area');
if (!ed) return { setupError: `no RichEdit document in the UIA tree: ${[...new Set(nodes.map((n) => n.role))]}` };
await a.type(ed, 'Alpha beta gamma\nSecond line');
const text = String(await a.text(ed));
return { pass: /Alpha beta gamma(\r\n|\r|\n)Second line/.test(text), observed: { text } };
