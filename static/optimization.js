"use strict";

// Keep the form mounted across progress updates and repository-local history refreshes.
function openOptimization() {
  clearTimeout(openOptimization.timer);
  const page = $("#optimization-page");
  page.hidden = !S.repo;
  if (!S.repo) return;
  if (page.dataset.data !== S.data) {
    page.dataset.data = S.data;
    const field = (name, input) => h("label", {}, name, input);
    const models = S.pipeline.models.filter(m => !/^(agy:|gemini-)/.test(m));
    const form = h("form", { id:"study-form" },
      h("h2", {}, "New optimization"),
      field("Reference issue", h("select", {name:"issue", required:true})),
      h("small", {}, "Replay from the original commit using the current pipeline. Publishing and approval steps are excluded."),
      field("Optimization prompt", h("textarea", {name:"prompt", required:true, rows:6},
        "Reduce cost while maintaining solution quality. Keep the implementation model unchanged.")),
      field("Optimizer model", h("select", {name:"model", required:true}, models.map(m => h("option", {}, m)))),
      field("Optimizer effort", h("select",{name:"effort"},effortOptions(null,"Default"))),
      h("div", {class:"study-row"},
        field("Max runs", h("input",{type:"number",name:"runs",min:1,max:100,value:4,required:true})),
        field("Budget ($)", h("input",{type:"number",name:"budget",min:0.01,step:0.01,value:5,required:true}))),
      h("small", {}, "One agent chooses experiments and evaluates results. Replays count toward the budget as steps finish. Optimizer cost is added at session end and may exceed the budget."),
      S.pipeline.steps.some(s=>s.id==="implementation")
        ? h("label",{}, h("input",{type:"checkbox",name:"lock_implementation"})," Lock current implementation model") : null,
      h("label", {class:"study-vm"}, h("input",{type:"checkbox",name:"vm"}), " Allow full VM access for the optimizer"),
      h("small", {}, "Use a trusted VM. System changes persist even if you reject the result. Prompt constraints rely on the agent."),
      h("button",{type:"submit",class:"primary"},"Start optimization"));
    form.onsubmit = async e => {
      e.preventDefault();
      const f = Object.fromEntries(new FormData(form));
      if (f.vm && !confirm("Allow the optimizer to change this machine with full user permissions? Changes persist immediately.")) return;
      form.querySelector("button").disabled = true;
      try {
        await api("POST","/api/optimizations",{...f,effort:f.effort||null,runs:+f.runs,budget:+f.budget,vm:!!f.vm,lock_implementation:!!f.lock_implementation});
      } catch (e) { toast(e.message); }
      finally { refreshStudies(); }
    };
    page.replaceChildren(form,h("section",{id:"studies"}));
  }
  refreshStudies();
}

async function refreshStudies() {
  clearTimeout(openOptimization.timer);
  const section = $("#studies");
  if (!section || S.page !== "optimization") return;
  const select = $("#study-form select");
  const previous = select.value;
  const issues = [...S.items.values()].filter(i => i.status === "done" && i.base_commit && i.runs.length);
  if (select.dataset.options !== JSON.stringify(issues.map(i=>i.id))) {
    select.dataset.options = JSON.stringify(issues.map(i=>i.id));
    select.replaceChildren(...issues.map(i => h("option",{value:i.id,selected:i.id===previous},i.id+" · "+i.title)));
    if (!issues.length) select.append(h("option",{value:""},"Complete an issue first"));
  }
  try {
    const studies = await api("GET","/api/optimizations");
    if (section !== $("#studies") || S.page !== "optimization") return;
    $("#study-form button").disabled = !issues.length || studies.some(s=>s.status==="running");
    const version = JSON.stringify(studies);
    if (section.version !== version) {
      // Preserve unfinished feedback when another study updates during polling.
      const drafts = new Map([...section.querySelectorAll(".follow-panel")].map(panel => [panel.id, panel]));
      const expanded = new Set([...section.querySelectorAll("details[open]")].map(d=>d.id));
      section.version = version;
      section.replaceChildren(...studies.map(studyCard));
      for (const d of section.querySelectorAll("details")) {
        d.open = expanded.has(d.id);
        const draft = drafts.get(d.id);
        if (draft && !draft.querySelector("button").disabled && draft.dataset.turn === d.dataset.turn) d.replaceWith(draft);
      }
      if (!studies.length) section.append(h("article",{},h("h2",{},"Experiment history"),
        h("p",{},"Start a study to compare cost, time and quality against a fresh baseline.")));
    }
  } catch (e) { toast(e.message); }
  if (S.page === "optimization" && section === $("#studies")) openOptimization.timer = setTimeout(refreshStudies,3000);
}

function followUpForm(s) {
  const turns = s.turns || [];
  const previous = turns.at(-1);
  const effort = previous ? previous.effort : s.request.effort;
  const recovery = s.status === "interrupted";
  const label = (name, control) => h("label", {}, name, control);
  const form = h("form", {class:"study-follow"},
    h("textarea",{name:"prompt",required:true,rows:3,"aria-label":"Follow-up prompt",
      placeholder:"Keep A and B, drop C, then test the revision once."},
      recovery ? "Resume the interrupted study from where you left off." : ""),
    h("div",{class:"study-row"},
      label("Max new runs",h("input",{type:"number",name:"runs",min:0,max:100,required:true,
        value:recovery ? Math.max(0,s.request.runs-s.trials.length) : 1})),
      label("Turn budget ($)",h("input",{type:"number",name:"budget",min:0.01,step:0.01,required:true,
        value:Math.max(0.01,s.request.budget-s.spent).toFixed(2)})),
      label("Optimizer effort",h("select",{name:"effort"},effortOptions(effort,"Default")))),
    h("small",{},"Set runs to 0 for questions. Changes need a tested candidate. Cost is added to the study total when the session ends."),
    h("label",{},h("input",{type:"checkbox",name:"fresh"})," Use a fresh session with saved study history"),
    h("button",{type:"submit",class:"primary"},recovery?"Resume study":"Send follow-up"));
  form.onsubmit=async e=>{
    e.preventDefault();
    const f=Object.fromEntries(new FormData(form));
    if (!f.prompt.trim()) return toast("Enter a follow-up prompt.");
    if (s.request.vm && !confirm("Continue with full VM access? System changes persist immediately.")) return;
    const button=form.querySelector("button");
    button.disabled=true;
    try {
      await api("POST","/api/optimizations/"+s.id+"/continue",{
        prompt:f.prompt.trim(),runs:+f.runs,budget:+f.budget,effort:f.effort||null,turn:turns.length,fresh:!!f.fresh
      });
      refreshStudies();
    } catch (e) { button.disabled=false; toast(e.message); }
  };
  return h("details",{id:s.id+"-continue",class:"follow-panel","data-turn":turns.length},
    h("summary",{},recovery?"Resume interrupted optimization":"Continue conversation"),form);
}

function studyCard(s) {
  const dollars = n => "$"+n.toFixed(4);
  const action = (name,label) => h("button",{class:name==="accept"?"primary":"",onclick:async e=>{
    if (name==="accept" && !confirm("Commit the reviewed environment changes to "+S.main+" and replace the active pipeline and prompts?")) return;
    e.target.disabled=true;
    try { await api("POST","/api/optimizations/"+s.id+"/"+name); }
    catch (e) { toast(e.message); e.target.disabled=false; }
    refreshStudies();
  }},label);
  const details = (id,label,text) => h("details",{id:s.id+"-"+id},h("summary",{},label),h("pre",{},text));
  const baseline = s.trials.find(t=>t.baseline) ?? (s.submitted ? null : s.trials[0]);
  const rows = s.trials.map((t,i)=>{
    const tokens = t.steps.reduce((sum,r)=>sum+["input","output","cache_read","cache_write"].reduce((v,k)=>v+(r.tokens?.[k]||0),0),0);
    const steps = t.steps.map(r=>{
      const seconds = Math.round((Date.parse(r.ended)-Date.parse(r.started))/1000);
      const u = r.tokens;
      return r.step+" · "+r.model+" · "+dollars(r.cost_usd||0)+" · "+seconds+"s · "+(r.outcome||"")+
        (u ? "\n"+u.input+" input · "+u.output+" output · "+u.cache_read+" cache read · "+u.cache_write+" cache write" : "");
    }).join("\n");
    return h("tr",{class:s.selected===i+1?"winner":""},
      h("td",{},s.selected===i+1?"✓ ":"",i+1),
      h("td",{},details(i,(t.baseline ? "Baseline · " : "")+(t.hypothesis || "Repeat"),t.commit+"\n"+steps+"\n\n"+t.assessment)),
      h("td",{},dollars(t.cost)),h("td",{},Math.round(t.seconds)+"s"),
      h("td",{},tokens.toLocaleString()),h("td",{},t.running ? "Running" : t.assessment.replaceAll("*","").split(/[\s:.,]/)[0]||"Unrated"));
  });
  return h("article",{},
    h("div",{class:"study-row"},h("strong",{},s.request.issue+" · "+s.status),h("span",{},s.trials.length+"/"+s.request.runs+" runs · "+dollars(s.spent)+" / $"+s.request.budget)),
    h("h2",{},s.title),details("prompt",s.request.model+" · Study settings",s.request.prompt+"\nOriginal optimizer effort: "+(s.request.effort||"Default")+"\nVM access: "+(s.request.vm?"full":"standard")+" · Implementation model: "+(s.request.lock_implementation?"locked":"unlocked")+"\nBase "+s.base+"\n"+S.data+"/optimizations/"+s.id),
    ...(s.turns||[]).flatMap((t,i)=>[
      details("previous-"+i,"Previous report · "+(t.prior_selection?"Run "+t.prior_selection:"No selection"),t.prior_report || "No report"),
      h("div",{class:"study-feedback"},h("strong",{},"You · "+(t.effort||"default")+" effort"),h("p",{},t.prompt)),
      t.error && h("p",{class:"study-caution"},t.error)
    ]),
    s.phase && h("p",{},s.phase),
    s.activity?.length ? details("activity","Recent optimizer activity",s.activity.join("\n")) : null,
    s.status==="completed" && s.submitted && !s.selected ? h("strong",{},"Keep current environment") : null,
    rows.length ? h("div",{class:"study-grid"},h("table",{},h("thead",{},h("tr",{},["#","Experiment","Cost","Time","Tokens",s.submitted || s.status==="running" ? "Agent verdict" : "Quality"].map(k=>h("th",{},k)))),h("tbody",{},rows))) : null,
    s.report && s.status!=="running" && h("p",{},s.report),
    s.changes.length ? h("p",{},h("strong",{},"Reported VM changes"),"\n"+s.changes.join("\n")) : null,
    s.selected && baseline && baseline!==s.trials[s.selected-1] && s.trials[s.selected-1].cost >= baseline.cost
      ? h("p",{class:"study-caution"},"The selected run did not reduce cost compared with the baseline.") : null,
    s.pipeline_diff && details("pipeline","Compare pipeline with baseline",s.pipeline_diff),
    s.diff && details("diff","Review changes from run "+s.selected,s.diff),
    (s.status==="completed" && s.submitted) || s.status==="interrupted" ? followUpForm(s) : null,
    s.status==="running" ? action("stop","Stop optimization") : null,
    s.status==="completed" ? h("div",{class:"study-actions"},action("reject",s.diff?"Reject":"Dismiss"),s.diff && action("accept","Accept optimization")) : null);
}
