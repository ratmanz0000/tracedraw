const gk42Grid = [1, 2, 3, 8, 9, 4, 7, 6, 5];
const gk42Mod = (n, m) => ((n % m) + m) % m;

function gk42Coordinate(value) {
  const text = String(value ?? "").replace(/\s/g, "").replace(",", ".");
  if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$/.test(text)) return NaN;
  const n = Number(text);
  return Number.isFinite(n) && Math.abs(n) <= 1e9 ? n : NaN;
}

function gk42Fit(p, g) {
  const u = [p[1].x - p[0].x, p[1].y - p[0].y];
  const v = [p[2].x - p[0].x, p[2].y - p[0].y];
  const det = u[0]*v[1] - u[1]*v[0];
  if (!Number.isFinite(det) || Math.abs(det) < 1e-9) return null;
  const axis = key => {
    const j = g[1][key] - g[0][key], k = g[2][key] - g[0][key];
    const a = (j*v[1] - u[1]*k)/det, b = (u[0]*k - j*v[0])/det;
    return [a, b, g[0][key] - a*p[0].x - b*p[0].y];
  };
  const x = axis("x"), y = axis("y");
  const scale = x[0]*y[1] - x[1]*y[0];
  return [...x, ...y, scale].every(Number.isFinite) && scale !== 0 ? {x, y} : null;
}

function gk42Square(x, y) {
  x = Math.floor(x); y = Math.floor(y);
  const row = Math.min(2, Math.floor((1000 - gk42Mod(y, 1000))*3/1000));
  const col = Math.floor(gk42Mod(x, 1000)*3/1000);
  const km = n => String(gk42Mod(Math.floor(n/1000), 100)).padStart(2, "0");
  return km(y) + km(x) + gk42Grid[row*3+col];
}

const labels = {
  ru: ["ГК-42","Выставить точки","На листе / ГК-42","Y, мм","X, мм","Y, м","X, м","Δ, м","Сброс","Применить","У курсора: X/Y","У курсора: улитка","Состояние","Укажите опору","Выберите три точки вне одной прямой","Введите три пары координат одной зоны","Калибровка выполнена","Очистить измерения"],
  uk: ["ГК-42","Виставити точки","На аркуші / ГК-42","Y, мм","X, мм","Y, м","X, м","Δ, м","Скинути","Застосувати","Біля курсора: X/Y","Біля курсора: равлик","Стан","Укажіть опору","Виберіть три точки поза однією прямою","Введіть три пари координат однієї зони","Калібрування виконано","Очистити вимірювання"],
  en: ["GK-42","Place points","Page / GK-42","Y, mm","X, mm","Y, m","X, m","Δ, m","Reset","Apply","At cursor: X/Y","At cursor: square","Status","Pick reference","Choose three non-collinear points","Enter three coordinate pairs in one zone","Calibrated","Clear measurements"]
};
const language = typeof traceDrawLocale === "string" ? traceDrawLocale.split(/[-_]/)[0] : "ru";
const [title,place,table,yPage,xPage,yGK,xGK,delta,reset,apply,xy,square,status,pick,triangle,invalid,ready,clear] = labels[language] || labels.en;
const colors = [[214,48,49],[9,132,227],[230,150,0]];
function project(fit,p) {
  const axis = ([a,b,c]) => a*p.x + b*p.y + c;
  return {x:axis(fit.x), y:axis(fit.y)};
}
function update(values, points, firstMeasurement = 3) {
  const rows = values.coordinates.rows;
  const refs = rows.slice(0,3).map(r=>({x:gk42Coordinate(r[0]),y:gk42Coordinate(r[1])}));
  const zones = new Set(refs.filter(p=>p.y>=1000000 && p.y<=60999999).map(p=>Math.floor(p.y/1000000)));
  const valid = refs.length===3 && refs.every(p=>Number.isFinite(p.x)&&Number.isFinite(p.y)) && zones.size<=1;
  const fit = valid && points.length>=3 ? gk42Fit(points,refs) : null;
  const visible = points.slice(0,3).concat(points.slice(firstMeasurement));
  const result = visible.map((p,i)=>{
    const g = fit && project(fit,p);
    const prev = i && fit && project(fit,visible[i===3 ? 0 : i-1]);
    return [p.x.toFixed(2),p.y.toFixed(2),g ? String(Math.round(g.x)) : "",g ? String(Math.round(g.y)) : "",
      prev ? String(Math.round(Math.hypot(g.x-prev.x,g.y-prev.y))) : ""];
  });
  return {panel:{coordinates:points.slice(0,3).map((_,i)=>rows[i] || ["",""]),measurements:result.slice(3),status:points.length<3 ? pick+" "+(points.length+1) : fit ? ready : invalid},pointerState:fit};
}
// After clearing measurements the host still owns the original click history.
// The visible row count tells us how much of its measurement suffix to keep.
function measurementStart(values,count) {
  return Math.max(3,count-Math.max(0,values.measurements.rows.length));
}
const exportLabels = ({
  ru:["Копировать","Текст для копирования (Ctrl+A, Ctrl+C)","На листе, мм","ГК-42, м"],
  uk:["Копіювати","Текст для копіювання (Ctrl+A, Ctrl+C)","На аркуші, мм","ГК-42, м"],
  en:["Copy","Text to copy (Ctrl+A, Ctrl+C)","Page, mm","GK-42, m"]
})[language] || ["Copy","Text to copy (Ctrl+A, Ctrl+C)","Page, mm","GK-42, m"];
function exportTable(values,points,csv) {
  const [,,page,map] = exportLabels;
  const lines = [["№",page+" Y",page+" X","Y, "+map,"X, "+map,delta]];
  const state = update(values,points,measurementStart(values,points.length));
  const fit = state.pointerState;
  const mm = n => csv ? String(n) : n.toFixed(2);
  const append = (p,i,d) => {
    const g = fit && project(fit,p);
    lines.push([i+1,mm(p.y),mm(p.x),g ? Math.round(g.y) : "",g ? Math.round(g.x) : "",d]);
  };
  points.slice(0,3).forEach((p,i)=>append(p,i,""));
  points.slice(measurementStart(values,points.length)).forEach((p,i)=>
    append(p,i,state.panel.measurements[i]?.[4] || ""));
  return {panel:{exportText:lines.map(row=>row.join(csv ? ";" : "\t")).join("\n")+"\n"}};
}
const panelWords = ({
  ru:["Экспорт активного слоя (CSV)","Название или текст","Записывать измерения","Точки · таблица","Точки · CSV","Слой пуст"],
  uk:["Експорт активного шару (CSV)","Назва або текст","Записувати вимірювання","Точки · таблиця","Точки · CSV","Шар порожній"],
  en:["Export active layer (CSV)","Name or text","Record measurements","Points · table","Points · CSV","Layer is empty"]
})[language] || ["Export active layer (CSV)","Name or text","Record measurements","Points · table","Points · CSV","Layer is empty"];
function exportActiveLayer(values, points) {
  const fit = update(values, points, measurementStart(values, points.length)).pointerState;
  if (!fit) return {panel:{exportText:"",status:invalid}};
  const layer = ActiveDocument.ActiveLayer;
  const rows = [[panelWords[1],yGK,xGK]];
  layer.Shapes.forEach(shape => {
    const labels = [];
    if (shape.Type === "Group") {
      const stack = shape.Children.slice().reverse();
      while (stack.length) {
        const child = stack.pop();
        if (child.IsText && child.Text.trim()) labels.push(child.Text);
        if (child.ChildType === "Group") {
          const nested = child.Children;
          for (let i=nested.length-1;i>=0;i--) stack.push(nested[i]);
        }
      }
    }
    const label = labels.join("\n") || shape.Text || shape.Name || shape.Type;
    const g = project(fit,{x:shape.CenterX,y:shape.CenterY});
    rows.push([label,Math.round(g.y),Math.round(g.x)]);
  });
  if (rows.length === 1) return {panel:{exportText:"",status:panelWords[5]}};
  const quote = value => '"'+String(value).replace(/"/g,'""')+'"';
  return {panel:{exportText:rows.map(row=>row.map(quote).join(";")).join("\r\n"),status:layer.Name+" · "+(rows.length-1)}};
}
const TraceDrawPlugin = {
  name:"GK-42", version:"0.4.0", localizedPanel:true, description:title,
  panel:{title,controls:[
    {type:"button",id:"start",label:place,run(values,points=[]) {
      if(points.length) return update(values,points,measurementStart(values,points.length));
      return {canvasTool:0,panel:{coordinates:[],measurements:[],exportText:"",status:pick+" 1"}};
    }},
    {type:"table",id:"coordinates",label:({ru:"Опоры ГК-42",uk:"Опори ГК-42",en:"GK-42 references"}[language] || "GK-42 references"),columns:[{title:xGK,editable:true},{title:yGK,editable:true}],rows:[]},
    {type:"button",id:"apply",label:apply,run(values,points=[]){return update(values,points,measurementStart(values,points.length));}},
    {type:"text",id:"status",label:status,value:""},
    {type:"toggle",id:"xy",label:xy,value:true},{type:"toggle",id:"square",label:square,value:true},
    {type:"toggle",id:"record",label:panelWords[2],value:false},
    {type:"table",id:"measurements",label:({ru:"Измерения",uk:"Вимірювання",en:"Measurements"}[language] || "Measurements"),columns:[{title:xPage},{title:yPage},{title:xGK},{title:yGK},{title:delta}],rows:[]},
    {type:"button",id:"clear",label:clear,run(values,points=[]){return update(values,points,points.length);}},
    {type:"button",id:"layerCsv",label:panelWords[0],run:exportActiveLayer},
    {type:"button",id:"copy",label:panelWords[3],run(values,points=[]){return exportTable(values,points,false);}},
    {type:"button",id:"csv",label:panelWords[4],run(values,points=[]){return exportTable(values,points,true);}},
    {type:"text",id:"exportText",label:exportLabels[1],value:""},
    {type:"button",id:"reset",label:reset,run(){return {canvasTool:null,panel:{coordinates:[],measurements:[],exportText:"",status:""}};}}
  ]},
  canvasTools:[{name:place,panelOnly:true,
    onPointer(event,fit){
      const {x,y}=project(fit,event), parts=[];
      if(event.toggles.square)parts.push(gk42Square(x,y));
      if(event.toggles.xy)parts.push("X "+Math.round(x)+"  Y "+Math.round(y));
      return parts.join("  ");
    },
    onClick(event){
      const i=event.points.length, p={x:event.x,y:event.y};
      if(i>=3 && !event.values.record) return {retry:true};
      if(i===2){
        const [a,b]=event.points;
        if(Math.abs((b.x-a.x)*(p.y-a.y)-(b.y-a.y)*(p.x-a.x))<1e-9)
          return {retry:true,panel:{status:triangle}};
      }
      const result=update(event.values,[...event.points,p],measurementStart(event.values,i));
      if (i>=3 && !result.pointerState) return {retry:true,panel:{status:invalid}};
      return i<3 ? {...result,marker:String(i+1),markerColor:colors[i]} : result;
    }
  }]
};
