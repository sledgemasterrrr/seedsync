import { mount } from "svelte";
import Root from "./Root.svelte";
import "./app.css";
import { start } from "./lib/state.svelte";

void start();
const target = document.getElementById("app");
if (!target) throw new Error("missing #app");
export default mount(Root, { target });
