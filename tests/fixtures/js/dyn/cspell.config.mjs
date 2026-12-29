export const settings = { words: ["helo"] };
for (const w of ["wrld"]) settings.words.push(w.repeat(1));
export default new Map([["words", settings.words]]).size ? Object.fromEntries(new Map([["words", settings.words]])) : {};
